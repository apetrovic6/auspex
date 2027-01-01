//! Drawing the view model: the list, the detail panel, the status bar and the overlays.
//!
//! Pure over its inputs (the view model, the shell's interaction state, the theme, the live
//! keymap, the log and a frame counter), so the snapshot tests draw it on ratatui's
//! `TestBackend` with no terminal and no clock. Spinners animate from the frame counter.
//!
//! Every string drawn from outside (machine names, reasons, targets, tags, notes) comes from
//! the domain's report or from the log, both of which sanitised it where it entered.
//! Widths are measured in terminal cells and everything is cut with an ellipsis, so a long
//! or wide name never moves a column.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use auspex_core::{
    ActionResult, ActionStatus, ActionView, ConfirmKind, ConfirmView, Event, FreezeView,
    HistoryView, HostState, InputsView, JournalView, Mode, Phase, PreviewView, SourceStatus,
    UnitJournalView, VarsView, ViewModel,
};
use auspex_domain::alerts::Alert;
use auspex_domain::behind::{self, DeployedCommit};
use auspex_domain::files;
use auspex_domain::fleet::{Lint, TargetSource};
use auspex_domain::listing::{ListRow, NO_TAG};
use auspex_domain::observe::{HealthSource, StorePath};
use auspex_domain::report::MachineReport;
use auspex_domain::restarts::LineKind;
use auspex_domain::status::Badge;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::input::{Input, Prompt, Screen};
use crate::keymap::{Action, Key, Keymap};
use crate::output::{Output, Stream};
use crate::packages::{self, Kind};
use crate::theme::{Role, Theme};

/// At this width or more, list and detail sit side by side.
pub const WIDE: u16 = 100;

/// The badge column's width in cells: room for `↑◆⚠⟳`.
pub const BADGE_CELLS: usize = 4;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Frames per spinner step (at the TUI's 30 frames a second, about 7 steps a second).
const FRAMES_PER_STEP: u64 = 4;

/// The spinner glyph for `frame`.
#[must_use]
pub fn spinner(frame: u64) -> &'static str {
    let step = usize::try_from(frame / FRAMES_PER_STEP).unwrap_or(0) % SPINNER.len();
    SPINNER[step]
}

/// The shell-side state the drawing needs besides the view model.
#[derive(Debug, Clone, Default)]
pub struct Ui {
    /// Keys, prompts and the shell's own overlays.
    pub input: Input,
    /// The list's first visible row, kept between frames so the list scrolls only when the
    /// selection leaves it.
    pub offset: usize,
    /// The list's visible height in the last frame, for half pages.
    pub page: usize,
    /// Frames drawn, for the spinners.
    pub frame: u64,
    /// Probes currently waiting in the SSH connect/authentication phase.
    pub approvals: usize,
    /// The last thing auspex could not do besides the action itself (the action log failed).
    pub warning: Option<String>,
    /// The question the last frame drew whole (its `ConfirmView::serial`), and when a frame
    /// first did. A question is answered only after it has been on screen for
    /// [`QUESTION_DWELL`]: see [`Ui::key`].
    pub confirm_seen: Option<(u64, Instant)>,
    /// The preview the last frame drew (its machine and system), and when a frame first did. It
    /// opens by itself, so it takes no key before [`QUESTION_DWELL`] has passed.
    pub preview_seen: Option<(String, Instant)>,
    /// Which asking of `:journal` was last seen, and when first.
    pub unit_asked: Option<(u64, Instant)>,
}

/// How long a question must have been on screen, whole, before a key may answer it.
///
/// A frame is drawn every 33 ms, so "a frame has drawn it" alone is passed by a `y` typed
/// right behind the `u` by habit (80 to 150 ms between keys), and over a slow link a frame can
/// still be in flight. The question names the machine and the system: it has to be readable
/// first. A deliberate operator loses 0.3 s.
pub const QUESTION_DWELL: Duration = Duration::from_millis(300);

impl Ui {
    /// Handles one key against `view`: the events to send, in order.
    ///
    /// While a question is open and has not been on screen, whole, for [`QUESTION_DWELL`], the
    /// key is discarded, not answered. The question names the machine and the system; an answer
    /// typed before it could be read (typeahead, `Ayuy` in one burst, a `y` typed right behind
    /// the `u` by habit) is not an answer to it. Every question is a new one to draw and wait
    /// for. `now` is when the key arrived.
    pub fn key(
        &mut self,
        key: Key,
        view: &ViewModel,
        since_refresh: Duration,
        keymap: &Keymap,
        now: Instant,
    ) -> Vec<Event> {
        if self.question_unseen(view, now) || self.preview_unseen(view, now) {
            return Vec::new();
        }
        let query = view
            .search
            .as_ref()
            .map(|s| s.query.clone())
            .unwrap_or_default();
        let mut screen = Screen::from_view(view, self.page.max(1), since_refresh);
        screen.unit_asking_for = view.unit_journal.as_ref().and_then(|j| {
            let asked = self.seen_asking(j.asked, now);
            j.hosts
                .iter()
                .any(|h| h.state == HostState::Waiting)
                .then(|| now.saturating_duration_since(asked))
        });
        self.input.under_cursor = view
            .selected
            .and_then(|i| view.report.machines.get(i))
            .map(|m| m.name.clone());
        if let Some(inspector) = &view.inspector {
            self.input.inspector.follow(inspector);
        }
        self.input.key(key, screen, keymap, &query)
    }

    /// When the asking `number` of `:journal` was first seen, by a frame or a key.
    const fn seen_asking(&mut self, number: u64, now: Instant) -> Instant {
        match self.unit_asked {
            Some((seen, since)) if seen == number => since,
            _ => {
                self.unit_asked = Some((number, now));
                now
            }
        }
    }

    /// Handles pasted text (bracketed paste, so it is not typed): never an answer to a
    /// question except no, and never a command.
    ///
    /// With a question open, a paste is a no once the question could be read (and nothing
    /// before). With a prompt open, the text goes into it as typed, without control characters
    /// (a pasted newline must not submit it). Otherwise it is ignored: pasted `uy` is not `u`
    /// and `y`.
    pub fn paste(
        &mut self,
        text: &str,
        view: &ViewModel,
        since_refresh: Duration,
        keymap: &Keymap,
        now: Instant,
    ) -> Vec<Event> {
        if view.confirm.is_some() {
            return if self.question_unseen(view, now) {
                Vec::new()
            } else {
                vec![Event::ConfirmAnswer(false)]
            };
        }
        if self.input.prompt.is_none() && !(view.inspector.is_some() && self.input.inspector.typing)
        {
            return Vec::new();
        }
        let mut events = Vec::new();
        for c in text.chars().filter(|c| !c.is_control()) {
            events.extend(self.key(Key::char(c), view, since_refresh, keymap, now));
        }
        events
    }

    /// A preview is over the screen and was drawn less than [`QUESTION_DWELL`] ago: the key
    /// was meant for what it covered.
    fn preview_unseen(&self, view: &ViewModel, now: Instant) -> bool {
        view.confirm.is_none()
            && !self.input.typing(view.inspector.is_some())
            && view.preview.as_ref().is_some_and(|p| {
                !matches!(&self.preview_seen, Some((seen, since))
                    if *seen == p.system && now.saturating_duration_since(*since) >= QUESTION_DWELL)
            })
    }

    /// A question is open that has not been on screen, whole, for [`QUESTION_DWELL`] at `now`.
    fn question_unseen(&self, view: &ViewModel, now: Instant) -> bool {
        view.confirm
            .as_ref()
            .is_some_and(|c| match self.confirm_seen {
                Some((serial, since)) if serial == c.serial => {
                    now.saturating_duration_since(since) < QUESTION_DWELL
                }
                _ => true,
            })
    }
}

/// Everything that does not change frame to frame.
pub struct Context<'a> {
    /// Colours.
    pub theme: &'a Theme,
    /// For the help overlay.
    pub keymap: &'a Keymap,
    /// The fleet flake, as given.
    pub flake: &'a str,
    /// The log, oldest first.
    pub log: &'a [String],
    /// The streamed output of updates and builds, for the Log tab.
    pub output: &'a Output,
    /// When this frame is drawn: the time a question is first on screen is read from it.
    pub now: Instant,
}

/// `s` cut to `width` cells, with `…` when cut, and padded with spaces to exactly `width`.
#[must_use]
pub fn fit(s: &str, width: usize) -> String {
    let w = s.width();
    if w <= width {
        return format!("{s}{}", " ".repeat(width - w));
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw > width - 1 {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push('…');
    used += 1;
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// `s` cut to `width` cells with `…`, not padded.
#[must_use]
pub fn cut(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    fit(s, width).trim_end().to_owned()
}

/// A row's badges, primary first, each with its glyph (a spinner for the two pending ones).
#[must_use]
pub fn badge_glyphs(m: &MachineReport, frame: u64) -> Vec<(Badge, &'static str)> {
    let glyph = |b: Badge| b.glyph().unwrap_or_else(|| spinner(frame));
    std::iter::once(m.status)
        .chain(m.badges.iter().copied().filter(|b| *b != m.status))
        .map(|b| (b, glyph(b)))
        .collect()
}

/// The badge cell: glyphs in their colours, padded to [`BADGE_CELLS`].
fn badge_spans(m: &MachineReport, frame: u64, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (b, g) in badge_glyphs(m, frame) {
        let w = g.width();
        if used + w > BADGE_CELLS {
            break;
        }
        used += w;
        spans.push(Span::styled(g, theme.badge(b)));
    }
    spans.push(Span::raw(" ".repeat(BADGE_CELLS - used)));
    spans
}

/// Draws one frame.
pub fn draw(frame: &mut Frame, view: &ViewModel, ui: &mut Ui, ctx: &Context<'_>) {
    let area = frame.area();
    let theme = ctx.theme;
    frame.render_widget(Block::default().style(theme.base()), area);
    let offered = offer_lines(view, area, ctx);
    let refusal = refusal_lines(view, ui, area, ctx);
    let prompt_height = u16::try_from(refusal.len()).unwrap_or(1).max(1);
    let [main, offer_rows, prompt_row, status_row] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(offered.len()).unwrap_or(0)),
        Constraint::Length(prompt_height),
        Constraint::Length(1),
    ])
    .areas(area);

    if area.width >= WIDE {
        let [list, detail] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(main);
        draw_list(frame, list, view, ui, theme);
        draw_detail(frame, detail, view, ctx);
    } else if ui.input.detail_open && !view.nothing_shown() {
        draw_detail(frame, main, view, ctx);
    } else {
        draw_list(frame, main, view, ui, theme);
    }

    frame.render_widget(Paragraph::new(offered), offer_rows);
    if refusal.is_empty() {
        draw_prompt_row(frame, prompt_row, view, ui, ctx);
    } else {
        frame.render_widget(Paragraph::new(refusal), prompt_row);
    }
    draw_status(frame, status_row, view, ui, ctx);

    if ui.input.log_open {
        draw_log(frame, main, ui, ctx);
    }
    if ui.input.diff_open {
        draw_diff(frame, main, view, ui, ctx);
    }
    if ui.input.runners_open {
        draw_runners(frame, main, view, ui, ctx);
    }
    if let Some(journal) = &view.journal {
        draw_journal(frame, main, journal, ui, ctx);
    }
    if let Some(journal) = &view.unit_journal {
        ui.seen_asking(journal.asked, ctx.now);
        draw_unit_journal(frame, main, journal, ui, ctx);
    }
    if let Some(inputs) = &view.inputs {
        draw_inputs(frame, main, inputs, ui, ctx);
    }
    if let Some(history) = &view.history {
        draw_history(frame, main, history, ui, ctx);
    }
    if let Some(vars) = &view.vars {
        draw_vars(frame, main, vars, ui, ctx);
    }
    if view.help_open {
        draw_help(frame, main, ctx);
    }
    // The whole screen but the status row, which still says what an action is doing.
    if let Some(inspector) = &view.inspector {
        let over = Rect {
            height: main.height + prompt_row.height,
            ..main
        };
        ui.input
            .inspector
            .draw(frame, over, inspector, theme, ui.frame, ctx.now);
    }
    // It opens by itself when its answer arrives, so it lies over whatever is open.
    let typing = ui.input.typing(view.inspector.is_some());
    ui.preview_seen = match (&view.preview, typing) {
        (Some(p), false) => match ui.preview_seen.take() {
            Some((seen, since)) if seen == p.system => Some((seen, since)),
            _ => Some((p.system.clone(), ctx.now)),
        },
        _ => None,
    };
    if let Some(preview) = view.preview.as_ref().filter(|_| !typing) {
        ui.input.preview_of.clone_from(&preview.machine);
        let over = Rect {
            height: main.height + prompt_row.height,
            ..main
        };
        draw_preview(frame, over, preview, ui, ctx);
    }
    // A question counts as drawn only if all of it fitted; one that did not (a small pane, a
    // resize that shrank it) starts its dwell afresh when it does.
    let whole = draw_confirm(frame, main, view, ctx);
    ui.confirm_seen = match (&view.confirm, whole) {
        (Some(c), true) => match ui.confirm_seen {
            Some((serial, since)) if serial == c.serial => Some((serial, since)),
            _ => Some((c.serial, ctx.now)),
        },
        _ => None,
    };
}

/// The refusal of an unknown tag, wrapped so that every tag there is can be read; empty when
/// the prompt row says something else. Not under a question, which needs the room itself, and
/// at most half the screen.
fn refusal_lines(view: &ViewModel, ui: &Ui, area: Rect, ctx: &Context<'_>) -> Vec<Line<'static>> {
    let refusal = view.notice.as_ref().filter(|n| {
        n.starts_with(NO_TAG)
            && ui.input.prompt.is_none()
            && ui.input.message.is_none()
            && view.confirm.is_none()
    });
    refusal.map_or_else(Vec::new, |text| {
        wrap(text, usize::from(area.width).max(1))
            .into_iter()
            .take(usize::from(area.height / 2).max(1))
            .map(|l| Line::from(Span::styled(l, ctx.theme.style(Role::Error))))
            .collect()
    })
}

/// The offers to roll back, above the prompt row: the first one, and how many more there are.
/// Wrapped, so its key is never cut off, and at most a third of a small pane.
fn offer_lines(view: &ViewModel, area: Rect, ctx: &Context<'_>) -> Vec<Line<'static>> {
    // One of a shown machine first: the keys act on no other.
    let hidden = |machine: &str| view.hides(machine);
    let Some(first) = view
        .offers
        .iter()
        .find(|o| !hidden(&o.machine))
        .or_else(|| view.offers.first())
    else {
        return Vec::new();
    };
    let key = |action| {
        ctx.keymap
            .keys_for(action)
            .into_iter()
            .next()
            .unwrap_or_else(|| "unbound".to_owned())
    };
    let mut text = if hidden(&first.machine) {
        format!(
            "{}: trouble after its update (hidden by the filter)",
            first.machine
        )
    } else {
        crate::history::offer(first, &key(Action::Rollback), &key(Action::History))
    };
    if view.offers.len() > 1 {
        let _ = write!(text, " (+{} more)", view.offers.len() - 1);
    }
    wrap(&text, usize::from(area.width).max(1))
        .into_iter()
        .take(usize::from(area.height / 3).max(1))
        .map(|l| Line::from(Span::styled(l, ctx.theme.style(Role::Warning))))
        .collect()
}

/// The list's title in `cells`. With a filter on it says so, and how many are shown and how
/// many hidden ones are in trouble; only the tags are cut when there is no room.
fn list_title(view: &ViewModel, cells: usize) -> String {
    let total = view.report.machines.len();
    let list = &view.list;
    if list.filter.is_empty() {
        return format!(" machines ({total}) ");
    }
    let shown = list
        .rows
        .iter()
        .filter(|r| matches!(r, ListRow::Machine(_)))
        .count();
    // Short of room, `of` becomes a slash and then `machines` goes, before any tag is cut.
    let heads = [
        format!(" machines ({shown} of {total}, "),
        format!(" machines ({shown}/{total}, "),
        format!(" ({shown}/{total}, "),
    ];
    let tail = match list.hidden_trouble {
        0 => ") ".to_owned(),
        n => format!("; ⚠{n} hidden) "),
    };
    let tags = list
        .filter
        .iter()
        .map(|t| format!("tag={t}"))
        .collect::<Vec<_>>()
        .join(" ");
    let head = heads
        .iter()
        .find(|h| h.width() + tags.width() + tail.width() <= cells)
        .unwrap_or(&heads[1]);
    let room = cells.saturating_sub(head.width() + tail.width()).max(1);
    format!("{head}{}{tail}", cut(&tags, room))
}

fn draw_list(frame: &mut Frame, area: Rect, view: &ViewModel, ui: &mut Ui, theme: &Theme) {
    let machines = &view.report.machines;
    let title = list_title(view, usize::from(area.width.saturating_sub(2)));
    let block = Block::bordered()
        .title(Span::styled(title, theme.style(Role::Title)))
        .border_style(theme.style(Role::Dim));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let height = usize::from(inner.height);
    ui.page = height;
    if !machines.is_empty() && view.list.rows.is_empty() {
        let tags: Vec<String> = view
            .list
            .filter
            .iter()
            .map(|t| format!("tag={t}"))
            .collect();
        let why = format!("no machine has {} (:filter clears)", tags.join(" and "));
        let lines: Vec<Line> = wrap(&why, usize::from(inner.width).max(1))
            .into_iter()
            .map(|l| Line::from(Span::styled(l, theme.style(Role::Dim))))
            .collect();
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }
    if machines.is_empty() {
        let what = match view.refresh.phase {
            Phase::NotStarted => "starting…",
            Phase::ListingMachines => "listing machines…",
            Phase::Scanning | Phase::Settled => "no machines",
        };
        frame.render_widget(
            Paragraph::new(Span::styled(what, theme.style(Role::Dim))),
            inner,
        );
        return;
    }
    // Scrolling counts lines, headings included; the cursor counts machines only.
    let rows = &view.list.rows;
    let selected = view.selected;
    let at = rows
        .iter()
        .position(|r| matches!(r, ListRow::Machine(i) if Some(*i) == selected))
        .unwrap_or(0);
    // The heading right above the cursor comes into view with it.
    let top = if at > 0 && height > 1 && matches!(rows.get(at - 1), Some(ListRow::Heading(_))) {
        at - 1
    } else {
        at
    };
    if top < ui.offset {
        ui.offset = top;
    } else if height > 0 && at >= ui.offset + height {
        ui.offset = at + 1 - height;
    }
    ui.offset = ui.offset.min(rows.len().saturating_sub(height.max(1)));

    let width = usize::from(inner.width);
    let longest = machines.iter().map(|m| m.name.width()).max().unwrap_or(0);
    // Name column: as wide as the longest name, but never more than 40% of the row, so the
    // status always has room.
    let name_cells = longest.min((width * 2 / 5).max(8));
    let matches = view
        .search
        .as_ref()
        .map_or(&[][..], |s| s.matches.as_slice());

    let lines: Vec<Line> = rows
        .iter()
        .skip(ui.offset)
        .take(height)
        .filter_map(|row| {
            let i = match row {
                ListRow::Heading(title) => {
                    return Some(Line::from(Span::styled(
                        cut(title, width),
                        theme.style(Role::Title),
                    )));
                }
                ListRow::Machine(i) => *i,
            };
            let m = machines.get(i)?;
            // A marker as well as the highlight, so the selection reads without colour.
            let mut spans = vec![Span::raw(if Some(i) == selected { "›" } else { " " })];
            spans.extend(badge_spans(m, ui.frame, theme));
            spans.push(Span::raw(" "));
            let name_style = if matches.contains(&i) {
                theme.style(Role::Match)
            } else {
                theme.style(Role::Text)
            };
            spans.push(Span::styled(fit(&m.name, name_cells), name_style));
            spans.push(Span::raw(" "));
            let rest = width.saturating_sub(1 + BADGE_CELLS + 1 + name_cells + 1);
            spans.push(Span::styled(
                fit(m.status.label(), rest),
                theme.style(Role::Dim),
            ));
            let line = Line::from(spans);
            Some(if Some(i) == selected {
                line.style(theme.style(Role::Selected))
            } else {
                line
            })
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

const fn source(s: TargetSource) -> &'static str {
    match s {
        TargetSource::Override => "config override",
        TargetSource::Inventory => "inventory deploy.targetHost",
        TargetSource::MachineName => "machine name",
    }
}

/// A store path as hash prefix and name: `0a1b2c3d nixos-system-terra-25.11`.
#[must_use]
pub fn short_path(path: &str) -> String {
    StorePath::new(path).map_or_else(
        |_| path.to_owned(),
        |p| format!("{} {}", &p.hash()[..8], p.name()),
    )
}

fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    #[expect(clippy::cast_precision_loss, reason = "a display value, one decimal")]
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

fn duration(seconds: u64) -> String {
    let (d, h, m) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {}s", seconds % 60)
    }
}

const fn health_source(s: HealthSource) -> &'static str {
    match s {
        HealthSource::Prometheus => "prometheus",
        HealthSource::Ssh => "ssh",
    }
}

/// The optional sources that are configured: a source that is not configured has no line of its own.
#[derive(Debug, Clone, Copy)]
pub struct PanelSources {
    /// `[cache]`.
    pub cache: bool,
    /// `[alertmanager]`.
    pub alerts: bool,
}

/// How much of a commit id the panel shows; `--json` has all of it.
const SHORT_COMMIT: usize = 12;

/// The deployed commit and how far behind `HEAD` it is, in one row.
fn revision_text(m: &MachineReport) -> String {
    let Some(revision) = m.deployed_revision.as_deref() else {
        return m
            .commits_behind_unknown
            .clone()
            .unwrap_or_else(|| "not set".to_owned());
    };
    let shown = DeployedCommit::parse(revision).map_or_else(
        || revision.to_owned(),
        |commit| commit.id()[..SHORT_COMMIT].to_owned(),
    );
    let files = files::describe(
        m.commits_touching_files,
        m.commits_touching_files_unknown.as_deref(),
    );
    match behind::describe(
        Some(revision),
        m.commits_behind.as_ref(),
        m.commits_behind_unknown.as_deref(),
        files.as_deref(),
    ) {
        Some(text) => format!("{shown} · {text}"),
        // Nothing is said after the id to carry the mark, and the short id cuts it off.
        None if DeployedCommit::parse(revision).is_some_and(|c| c.dirty()) => {
            format!("{shown}-dirty")
        }
        None => shown,
    }
}

/// The detail panel's lines for one machine: label, value, and an optional source.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "one entry per line of the panel, in the panel's order"
)]
pub fn detail_lines(
    m: &MachineReport,
    freeze: &FreezeView,
    sources: PanelSources,
    diff_key: Option<&str>,
    value_cells: usize,
) -> Vec<(&'static str, String)> {
    let mut out = vec![
        ("status", m.status.label().to_owned()),
        (
            "reason",
            packages::panel_reason(m).unwrap_or_else(|| "—".to_owned()),
        ),
        (
            "host",
            format!(
                "{} ({})",
                m.target.as_deref().unwrap_or("—"),
                source(m.target_source)
            ),
        ),
    ];
    // Right under the reason, where a short panel still shows it: whether `u` will refuse this
    // machine, and who can undo it. Nothing for a machine that is not frozen (unless it is
    // unknown which are, which is true of every machine).
    if let Some(why) = &freeze.unknown {
        out.insert(2, ("frozen", format!("unknown: {why}")));
    } else if freeze.declared.contains(&m.name) {
        out.insert(
            2,
            (
                "frozen",
                "yes, in config.toml (f cannot unfreeze it)".to_owned(),
            ),
        );
    } else if freeze.is_frozen(&m.name) {
        out.insert(2, ("frozen", "yes (f to unfreeze)".to_owned()));
    }
    // One row for the preview, right after the reason: health comes before the full block below,
    // which a short panel cuts, so this is what says a preview exists.
    if let Some(row) = packages::summary_row(m, diff_key, value_cells) {
        let at = if out.get(2).is_some_and(|(label, _)| *label == "frozen") {
            3
        } else {
            2
        };
        out.insert(at, row);
    }
    if let Some(e) = &m.target_error {
        out.push(("refused", e.clone()));
    }
    if let Some(b) = &m.build_host {
        out.push(("build", b.clone()));
    }
    out.push((
        "class",
        format!(
            "{}{}",
            match m.class {
                auspex_domain::fleet::MachineClass::Nixos => "nixos",
                auspex_domain::fleet::MachineClass::Darwin => "darwin",
            },
            {
                let tags: Vec<&str> = m.display_tags().collect();
                if tags.is_empty() {
                    String::new()
                } else {
                    format!("  tags: {}", tags.join(", "))
                }
            }
        ),
    ));
    if m.lints.is_empty() {
        out.push(("lints", "none".to_owned()));
    }
    for lint in &m.lints {
        let text = match lint {
            Lint::HostnameTarget { host } => format!("hostname target {host} (prefer an IP)"),
            Lint::SharedIp { ip, with } => {
                format!("{ip} is also {}: deploys refused", with.join(", "))
            }
        };
        out.push(("lint", text));
    }
    out.push((
        "current",
        m.current_system
            .as_deref()
            .map_or_else(|| "—".to_owned(), short_path),
    ));
    out.push((
        "pending",
        m.pending_system
            .as_deref()
            .map_or_else(|| "—".to_owned(), short_path),
    ));
    if let Some(state) = &m.system_state {
        out.push(("systemd", state.clone()));
    }
    out.push((
        "failed",
        match &m.failed_units {
            None => "unknown".to_owned(),
            Some(u) if u.is_empty() => "none".to_owned(),
            Some(u) => u.join(", "),
        },
    ));
    // No row without `[alertmanager]`: "unknown" would suggest something is broken.
    if sources.alerts {
        out.push((
            "alerts",
            match &m.alerts {
                None => "unknown".to_owned(),
                Some(a) if a.is_empty() => "none".to_owned(),
                Some(a) => a.iter().map(alert_text).collect::<Vec<_>>().join(", "),
            },
        ));
    }
    // After what is wrong now: the panel does not scroll, and this row can wrap.
    out.push(("revision", revision_text(m)));
    let h = &m.health;
    out.push((
        "uptime",
        h.uptime_seconds.map_or_else(
            || "—".to_owned(),
            |s| format!("{} ({})", duration(s.value), health_source(s.source)),
        ),
    ));
    out.push((
        "disk",
        h.root_disk.map_or_else(
            || "—".to_owned(),
            |s| {
                let d = s.value;
                format!(
                    "{} of {} used, {} free ({})",
                    bytes(d.used_bytes),
                    bytes(d.total_bytes),
                    bytes(d.available_bytes),
                    health_source(s.source)
                )
            },
        ),
    ));
    out.push((
        "load",
        h.load.map_or_else(
            || "—".to_owned(),
            |s| {
                format!(
                    "{:.2} {:.2} {:.2} ({})",
                    s.value.one,
                    s.value.five,
                    s.value.fifteen,
                    health_source(s.source)
                )
            },
        ),
    ));
    out.push((
        "memory",
        h.memory.map_or_else(
            || "—".to_owned(),
            |s| {
                format!(
                    "{} of {} free ({})",
                    bytes(s.value.available_bytes),
                    bytes(s.value.total_bytes),
                    health_source(s.source)
                )
            },
        ),
    ));
    // The package preview comes last, capped at a few lines: failed units and the systemd
    // state matter most just before an update, and the full list is on `d`.
    out.extend(packages::panel_rows(m, sources.cache, value_cells));
    out
}

/// `Name (severity): summary`, leaving out what an alert does not have.
fn alert_text(a: &Alert) -> String {
    let mut s = a.name().to_owned();
    if let Some(severity) = a.severity() {
        let _ = write!(s, " ({severity})");
    }
    if let Some(summary) = a.summary() {
        let _ = write!(s, ": {summary}");
    }
    s
}

const LABEL_CELLS: usize = 9;

fn draw_detail(frame: &mut Frame, area: Rect, view: &ViewModel, ctx: &Context<'_>) {
    let theme = ctx.theme;
    let m = view.selected.and_then(|i| view.report.machines.get(i));
    let title = m.map_or_else(|| " detail ".to_owned(), |m| format!(" {} ", m.name));
    let block = Block::bordered()
        .title(Span::styled(
            cut(&title, usize::from(area.width.saturating_sub(4))),
            theme.style(Role::Title),
        ))
        .border_style(theme.style(Role::Dim));
    let inner = block.inner(area);
    let Some(m) = m else {
        frame.render_widget(block, area);
        return;
    };
    let width = usize::from(inner.width);
    let value_cells = width.saturating_sub(LABEL_CELLS + 1).max(1);
    let mut lines = Vec::new();
    let mut badges = vec![
        Span::styled(fit("badges", LABEL_CELLS), theme.style(Role::Dim)),
        Span::raw(" "),
    ];
    for (b, g) in badge_glyphs(m, 0) {
        badges.push(Span::styled(g, theme.badge(b)));
        badges.push(Span::styled(
            format!(" {}  ", b.label()),
            theme.style(Role::Text),
        ));
    }
    lines.push(Line::from(badges));
    let room = usize::from(inner.height);
    let mut more = false;
    let diff_key = ctx.keymap.keys_for(Action::Diff).into_iter().next();
    for (label, value) in detail_lines(
        m,
        &view.freeze,
        PanelSources {
            cache: view.binary_cache,
            alerts: view.alertmanager != SourceStatus::NotConfigured,
        },
        diff_key.as_deref(),
        value_cells,
    ) {
        if lines.len() >= room {
            more = true;
            break; // nothing below the panel is drawn, so nothing below it is wrapped
        }
        // Values wrap onto continuation lines under themselves, never under the labels.
        let mut first = true;
        for chunk in wrap(&cap_value(&value), value_cells) {
            let label = if first { label } else { "" };
            first = false;
            lines.push(Line::from(vec![
                Span::styled(fit(label, LABEL_CELLS), theme.style(Role::Dim)),
                Span::raw(" "),
                Span::styled(chunk, theme.style(Role::Text)),
            ]));
        }
    }
    // The panel does not scroll, so it says when a taller window would show more.
    let block = if more || lines.len() > room {
        block.title_bottom(Span::styled(" … more ", theme.style(Role::Dim)))
    } else {
        block
    };
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The most of any one detail value that is wrapped: 2 KiB.
///
/// A deployed revision is 40
/// characters and a reason one line, but both come from a remote host (the probe allows
/// 256 KiB of output), and 2 KiB is already about thirty full lines at 80 columns. A
/// longer value is cut and ends in `…`; `--json` still carries it whole.
pub const DETAIL_VALUE_CAP: usize = 2048;

fn cap_value(value: &str) -> std::borrow::Cow<'_, str> {
    if value.len() <= DETAIL_VALUE_CAP {
        return value.into();
    }
    let mut end = DETAIL_VALUE_CAP;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end]).into()
}

/// `s` broken into pieces of at most `width` cells, at spaces where possible.
#[must_use]
pub fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in s.split(' ') {
        let w = word.width();
        let sep = usize::from(!line.is_empty());
        if used + sep + w <= width {
            if sep == 1 {
                line.push(' ');
            }
            line.push_str(word);
            used += sep + w;
            continue;
        }
        if !line.is_empty() {
            out.push(std::mem::take(&mut line));
        }
        // A word longer than the line is split by cells, in one pass over its characters
        // (review N2: rescanning the rest for every piece cost the square of the word's
        // length). Each piece takes at least one character: a two-cell character on a
        // one-cell line is a piece of its own and overflows by a cell, which the widget
        // clips; without that floor the piece was empty and this never ended (finding 1).
        let mut piece = String::new();
        let mut cells = 0;
        for c in word.chars() {
            let cw = c.width().unwrap_or(0);
            if cells + cw > width && !piece.is_empty() {
                out.push(std::mem::take(&mut piece));
                cells = 0;
            }
            piece.push(c);
            cells += cw;
        }
        line = piece;
        used = cells;
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

fn draw_prompt_row(frame: &mut Frame, area: Rect, view: &ViewModel, ui: &Ui, ctx: &Context<'_>) {
    let width = usize::from(area.width);
    let theme = ctx.theme;
    let line = match &ui.input.prompt {
        Some(Prompt::Search { input, .. }) => {
            let found = view.search.as_ref().map_or(0, |s| s.matches.len());
            let text = if input.trim_start().starts_with("tag=") {
                format!("/{input}▏  Enter filters")
            } else {
                format!(
                    "/{input}▏  {found} {}",
                    if found == 1 { "match" } else { "matches" }
                )
            };
            Line::from(Span::styled(cut(&text, width), theme.style(Role::Text)))
        }
        Some(Prompt::Command { input }) => Line::from(Span::styled(
            cut(&format!(":{input}▏"), width),
            theme.style(Role::Text),
        )),
        None => ui
            .input
            .message
            .as_ref()
            .or(view.notice.as_ref())
            .map_or_else(
                || {
                    Line::from(Span::styled(
                        cut(
                            &ctx.log.last().map_or_else(
                                || format!("fleet {}", ctx.flake),
                                |l| format!("log: {l}"),
                            ),
                            width,
                        ),
                        theme.style(Role::Dim),
                    ))
                },
                |m| Line::from(Span::styled(cut(m, width), theme.style(Role::Error))),
            ),
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// The CI badge as the status bar says it: `ci ok 0123abcd`.
///
/// `None` when `[forge]` is not configured (nothing to say, as for Prometheus). A short word and
/// the first eight characters of the commit; the reason is on the Log tab and in `--json`, except
/// for the one thing the operator can fix at once, which is said here.
#[must_use]
pub fn ci_text(view: &ViewModel) -> Option<String> {
    use auspex_domain::ci::CiState;
    let ci = &view.report.fleet_ci;
    let commit = ci
        .short_commit()
        .map(|c| format!(" {c}"))
        .unwrap_or_default();
    if view.refresh.ci_checking {
        return Some(format!("ci …{commit}"));
    }
    Some(match ci.state {
        CiState::Off => return None,
        CiState::Success => format!("ci ok{commit}"),
        CiState::Failure => format!("ci failed{commit}"),
        CiState::Pending => format!("ci pending{commit}"),
        CiState::None => format!("ci none{commit}"),
        CiState::NotPushed => format!("ci not pushed{commit}"),
        CiState::Unknown if ci.wants_forge_repo() => "ci unknown: set forge.repo".to_owned(),
        CiState::Unknown => format!("ci unknown{commit}"),
    })
}

/// The runners summary as the status bar says it, or `None` without a `[[runners.forge]]`.
#[must_use]
pub fn runners_text(view: &ViewModel) -> Option<String> {
    auspex_domain::runners::summary_line(&view.report.runner_forges, &view.report.runners)
}

/// The status bar's text: mode, the CI badge, the runners, refresh state, pending machines, Prometheus, Alertmanager, fleet
/// errors.
#[must_use]
pub fn status_text(view: &ViewModel, ui: &Ui) -> (String, Option<String>) {
    let refresh = match view.refresh.phase {
        Phase::NotStarted => "starting",
        Phase::ListingMachines => "listing machines",
        Phase::Scanning => "scanning",
        Phase::Settled if view.refresh.timed_out => "timed out",
        Phase::Settled => "settled",
    };
    let prometheus = match &view.prometheus {
        SourceStatus::NotConfigured => None,
        SourceStatus::NotAsked => Some("prom: not asked".to_owned()),
        SourceStatus::Pending => Some("prom: …".to_owned()),
        SourceStatus::Available => Some("prom: ok".to_owned()),
        SourceStatus::Unavailable { .. } => Some("prom: down, ssh".to_owned()),
    };
    let alertmanager = match &view.alertmanager {
        SourceStatus::NotConfigured => None,
        SourceStatus::NotAsked => Some("alerts: not asked".to_owned()),
        SourceStatus::Pending => Some("alerts: …".to_owned()),
        SourceStatus::Available => Some(match view.alerts_unmatched {
            0 => "alerts: ok".to_owned(),
            n => format!("alerts: {n} unmatched"),
        }),
        SourceStatus::Unavailable { .. } => Some("alerts: down".to_owned()),
    };
    let mut parts = vec![mode_label(view).to_owned()];
    // Right after the mode, before the refresh state: at 40 columns the bar is cut, and the badge
    // is the one part that is about the commit and not about this refresh. After the mode it fits
    // whole at 40 columns in every state, 'unknown: set forge.repo' included.
    parts.extend(ci_text(view));
    parts.push(refresh.to_owned());
    parts.push(format!("{} pending", view.refresh.pending_machines));
    // After the refresh state and the pending count, which stay on the bar at 40 columns as they
    // always did: the runners line is long (`runners: 7/8 online, 2 busy, 3 queued`) and is cut
    // there, where the tab (`R`) has all of it.
    parts.extend(runners_text(view));
    // The action first: what is running (or how the last one ended) matters more than the scan.
    if let Some(a) = &view.action {
        parts.insert(1, action_text(a));
    }
    if let Some(r) = &view.roll {
        parts.insert(1, roll_text(r));
    }
    // What the previews are doing: they are not "pending machines" (the status and badges are
    // final), but a settled-looking bar over a still-filling panel would say nothing.
    match view.refresh.diffs_pending {
        0 => {}
        1 => parts.push("1 diff collecting".to_owned()),
        n => parts.push(format!("{n} diffs collecting")),
    }
    if ui.approvals != 0 {
        let noun = if ui.approvals == 1 { "host" } else { "hosts" };
        parts.push(format!("ssh: connecting {} {noun}", ui.approvals));
    }
    parts.extend(prometheus);
    parts.extend(alertmanager);
    if let Some(c) = ui.input.count {
        parts.push(format!("count {c}"));
    }
    let mut errors: Vec<String> = Vec::new();
    // Not the unknown freezes: that error is written for `--json` readers, and is long. The bar
    // says what it costs, below.
    let fleet: Vec<_> = view
        .report
        .errors
        .iter()
        .filter(|e| e.kind != auspex_core::FleetErrorKind::FreezesUnknown)
        .collect();
    match fleet.as_slice() {
        [] => {}
        [one] => errors.push(format!("fleet error: {}", one.reason)),
        many => errors.push(format!("{} fleet errors: {}", many.len(), many[0].reason)),
    }
    if view.freeze.unknown.is_some() {
        // The reason is in the detail panel and the log; here, what it costs.
        errors.push("freezes unknown: u and f refused".to_owned());
    }
    if let Some(a) = &view.action
        && let ActionStatus::Ended(end) = &a.status
        && matches!(
            end.result,
            ActionResult::Failed | ActionResult::TimedOut | ActionResult::Refused
        )
    {
        // Plainly where it failed, and the fix when it is ssh's: the explanation first.
        errors.push(
            end.explanation
                .clone()
                .unwrap_or_else(|| end.summary.join(" | ")),
        );
    }
    // Nodes auspex cordoned and did not give back: where it can not be missed, with the way out.
    if let Some(r) = &view.roll
        && !r.left_cordoned.is_empty()
    {
        errors.push(format!(
            "LEFT CORDONED: {} (the Log tab has the kubectl command)",
            r.left_cordoned.join(", ")
        ));
    }
    if let Some(w) = &ui.warning {
        errors.push(format!("⚠ {w}"));
    }
    (
        (parts.join(" │ ")),
        (!errors.is_empty()).then(|| errors.join(" │ ")),
    )
}

fn draw_status(frame: &mut Frame, area: Rect, view: &ViewModel, ui: &Ui, ctx: &Context<'_>) {
    let theme = ctx.theme;
    let width = usize::from(area.width);
    let (text, errors) = status_text(view, ui);
    let help = ctx
        .keymap
        .keys_for(Action::Help)
        .first()
        .map(|k| format!(" {k} help"))
        .unwrap_or_default();
    // The mode word on its own: ACT in the warning colour, so it cannot be missed.
    let label = mode_label(view);
    let shown = cut(&text, width);
    // Split by characters, not bytes: a bar cut to a few cells ends in `…`, which is three bytes.
    let split = shown
        .char_indices()
        .nth(label.chars().count())
        .map_or(shown.len(), |(i, _)| i);
    let (head, tail) = shown.split_at(split);
    let head_role = if view.mode == Mode::Act {
        Role::Warning
    } else {
        Role::Title
    };
    let mut spans = vec![
        Span::styled(head.to_owned(), theme.style(head_role)),
        Span::styled(tail.to_owned(), theme.style(Role::Title)),
    ];
    let mut used = text.width().min(width);
    if let Some(e) = errors {
        let room = width.saturating_sub(used + 3);
        if room > 0 {
            spans.push(Span::styled(" │ ", theme.style(Role::Dim)));
            let e = cut(&e, room);
            used += 3 + e.width();
            spans.push(Span::styled(e, theme.style(Role::Error)));
        }
    }
    if used + help.width() <= width {
        spans.push(Span::raw(" ".repeat(width - used - help.width())));
        spans.push(Span::styled(help, theme.style(Role::Dim)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn centred(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// The help overlay's lines, from the live keymap: every action with its keys (an unbound
/// one says so). The badges are drawn under them.
#[must_use]
pub fn help_lines(keymap: &Keymap) -> Vec<(String, String)> {
    help_entries(keymap, None)
}

fn help_entries(keymap: &Keymap, room: Option<usize>) -> Vec<(String, String)> {
    let keys_of = |a| {
        let keys = keymap.keys_for(a);
        if keys.is_empty() {
            "(unbound)".to_owned()
        } else {
            keys.join(" ")
        }
    };
    Action::ALL
        .into_iter()
        // Shares the reboot's row: every row of the overlay costs a short pane a badge.
        .filter(|a| *a != Action::Rollback)
        .map(|a| {
            let mut keys = keys_of(a);
            let brief = room.is_some_and(|room| a.description().width() > room);
            let what = match a {
                Action::Reboot => {
                    keys = format!("{keys} {}", keys_of(Action::Rollback));
                    if brief {
                        "reboot / roll back".to_owned()
                    } else {
                        "reboot / roll back (act mode)".to_owned()
                    }
                }
                // Its key inside the tab is whatever scans.
                Action::Vars if !brief => keymap.keys_for(Action::Refresh).first().map_or_else(
                    || "vars tab".to_owned(),
                    |k| format!("vars tab ({k} there: ask again)"),
                ),
                _ if brief => a.brief().to_owned(),
                _ => a.description().to_owned(),
            };
            (keys, what)
        })
        .collect()
}

/// How wide the help overlay is, where the terminal allows it.
const HELP_CELLS: u16 = 56;

/// The cells a badge's label gets in the help legend, where there is room.
const LEGEND_CELLS: usize = 24;

const LEGEND: [Badge; 11] = [
    Badge::Checking,
    Badge::Evaluating,
    Badge::InSync,
    Badge::UpdatePending,
    Badge::Cached,
    Badge::FailedUnits,
    Badge::RebootNeeded,
    Badge::NotInstalled,
    Badge::Unreachable,
    Badge::EvalError,
    Badge::Frozen,
];

/// The badges' lines in a help overlay `inner_cells` wide, `per_row` of them to a row where they
/// fit.
fn legend_lines(inner_cells: usize, theme: &Theme, per_row: usize) -> Vec<Line<'static>> {
    // Two a row also needs the width for it. In a narrow pane each takes what its label needs,
    // and a pair too long for one row takes two: no label is cut in the middle.
    let wide = inner_cells >= 2 * (2 + LEGEND_CELLS);
    let mut lines = Vec::new();
    for pair in LEGEND.chunks(per_row) {
        // A glyph, a space and the label each, and two cells between them.
        let needed: usize = pair.iter().map(|b| 2 + b.label().width()).sum::<usize>() + 2;
        let tight = !wide && pair.len() > 1;
        let per_line = if tight && needed > inner_cells {
            1
        } else {
            pair.len()
        };
        for row in pair.chunks(per_line) {
            let mut spans = Vec::new();
            for b in row {
                let glyph = b.glyph().unwrap_or(SPINNER[0]);
                let cells = if tight && row.len() > 1 {
                    b.label().width() + 2
                } else {
                    LEGEND_CELLS
                };
                spans.push(Span::styled(glyph, theme.badge(*b)));
                spans.push(Span::raw(" "));
                spans.push(Span::styled(fit(b.label(), cells), theme.style(Role::Text)));
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// How wide the two-column help is, where the terminal allows it, and the least it needs.
const HELP_WIDE_CELLS: u16 = 80;
const HELP_WIDE_MIN_CELLS: u16 = 76;

fn help_entry(theme: &Theme, keys: &str, what: &str, keys_cells: usize) -> Vec<Span<'static>> {
    vec![
        Span::styled(fit(keys, keys_cells), theme.style(Role::Title)),
        Span::raw("  "),
        Span::styled(what.to_owned(), theme.style(Role::Text)),
    ]
}

fn keys_cells(entries: &[(String, String)]) -> usize {
    entries
        .iter()
        .map(|(k, _)| k.width())
        .max()
        .unwrap_or(0)
        .min(20)
}

/// The keys in two columns, `inner_cells` wide, and the badges three to a row under them: for a
/// pane too short for one column, as 80 by 24 is.
fn help_wide(keymap: &Keymap, inner_cells: usize, theme: &Theme) -> Vec<Line<'static>> {
    let column = inner_cells.saturating_sub(2) / 2;
    let keys = keys_cells(&help_entries(keymap, None));
    let entries = help_entries(keymap, Some(column.saturating_sub(keys + 2)));
    let (left, right) = entries.split_at(entries.len().div_ceil(2));
    let (left_keys, right_keys) = (keys_cells(left), keys_cells(right));
    let mut lines: Vec<Line> = left
        .iter()
        .enumerate()
        .map(|(row, (k, d))| {
            let what = fit(d, column.saturating_sub(left_keys + 2));
            let mut spans = help_entry(theme, k, &what, left_keys);
            if let Some((k, d)) = right.get(row) {
                spans.push(Span::raw("  "));
                spans.extend(help_entry(theme, k, d, right_keys));
            }
            Line::from(spans)
        })
        .collect();
    lines.extend(legend_lines(inner_cells, theme, 3));
    lines
}

/// The keys in one column, and the badges under them.
fn help_tall(keymap: &Keymap, area: Rect, theme: &Theme) -> Vec<Line<'static>> {
    let mut entries = help_entries(keymap, None);
    let cells = keys_cells(&entries);
    let mut lines: Vec<Line> = entries
        .iter()
        .map(|(k, d)| Line::from(help_entry(theme, k, d, cells)))
        .collect();
    let inner_cells = usize::from(centred(area, HELP_CELLS, 3).width.saturating_sub(2));
    // The blank line between the keys and the legend is the first thing to go when the keys
    // have grown past what the pane holds, and then the legend takes two badges a row: a help
    // that loses its last badge looks broken. Counted as drawn: a narrow pane splits pairs.
    let one_a_row = legend_lines(inner_cells, theme, 1);
    let height = usize::from(area.height);
    // Too tall even with two badges a row: the key that opened this is the one row the reader
    // does not need.
    if lines.len() + legend_lines(inner_cells, theme, 2).len() + 2 > height {
        let help = keymap.keys_for(Action::Help).join(" ");
        if let Some(at) = entries.iter().position(|(k, _)| *k == help) {
            entries.remove(at);
            lines.remove(at);
        }
    }
    let room = lines.len() + one_a_row.len();
    if room + 4 <= height {
        lines.push(Line::default());
    }
    if lines.len() + one_a_row.len() + 2 <= height {
        lines.extend(one_a_row);
    } else {
        lines.extend(legend_lines(inner_cells, theme, 2));
    }
    lines
}

fn draw_help(frame: &mut Frame, area: Rect, ctx: &Context<'_>) {
    let theme = ctx.theme;
    let mut lines = help_tall(ctx.keymap, area, theme);
    let mut width = HELP_CELLS;
    if lines.len() + 2 > usize::from(area.height) && area.width >= HELP_WIDE_MIN_CELLS {
        width = HELP_WIDE_CELLS;
        let inner_cells = usize::from(area.width.min(width).saturating_sub(2));
        lines = help_wide(ctx.keymap, inner_cells, theme);
    }
    // Where even that is too tall, `centred` keeps the overlay in the pane: the last badges go
    // and the frame stays.
    let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let rect = centred(area, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(Span::styled(" help ", theme.style(Role::Title)))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The rows of the Log tab from row `start`, each cut to `width` cells and coloured by where it
/// came from: standard output as text, standard error in its own colour, auspex's own words
/// dimmed.
fn log_rows(
    ctx: &Context<'_>,
    notes: bool,
    start: usize,
    height: usize,
    width: usize,
) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    if notes {
        return ctx
            .log
            .iter()
            .skip(start)
            .take(height)
            .map(|l| Line::from(Span::styled(cut(l, width), theme.style(Role::Text))))
            .collect();
    }
    if ctx.output.is_empty() {
        return [
            "no action has run yet.",
            "u updates the selected machine (act mode, A); b builds its pending system here.",
        ]
        .into_iter()
        .map(|l| Line::from(Span::styled(cut(l, width), theme.style(Role::Dim))))
        .collect();
    }
    ctx.output
        .window(start, height)
        .into_iter()
        .map(|l| {
            let role = match l.stream {
                Stream::Stdout => Role::Text,
                Stream::Stderr => Role::Stderr,
                Stream::Note => Role::Dim,
            };
            Line::from(Span::styled(cut(&l.text, width), theme.style(role)))
        })
        .collect()
}

/// The Log tab: the streamed output of the current and last action, or (Tab) the adapters'
/// notes. Scrollable; follows the tail until the operator scrolls up.
///
/// What is drawn is one window of the output, taken under the buffer's lock, never a copy of
/// the whole of it. The first visible row is written back into
/// [`LogTab::scroll`](crate::input::LogTab::scroll), and the drawing is what decides
/// whether the tab is still following: it is when nothing was scrolled up, or when the scroll
/// has come back to the end.
fn draw_log(frame: &mut Frame, area: Rect, ui: &mut Ui, ctx: &Context<'_>) {
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let notes = ui.input.log.notes || ctx.output.is_empty() && !ctx.log.is_empty();
    let inner_height = usize::from(rect.height.saturating_sub(2)).max(1);
    let (total, dropped, older) = if notes {
        (ctx.log.len(), 0, 0)
    } else {
        (
            ctx.output.rows(),
            ctx.output.dropped(),
            ctx.output.last_rows(),
        )
    };
    let last_start = total.saturating_sub(inner_height);
    let input = &mut ui.input;
    if input.log.unfollowed {
        // Lines dropped from the front since the last frame move every row of the current
        // action up: keep showing the same ones (the older action's rows do not move).
        let shift =
            usize::try_from(dropped.saturating_sub(input.log.dropped_seen)).unwrap_or(usize::MAX);
        if input.log.scroll >= older {
            input.log.scroll = input.log.scroll.saturating_sub(shift).max(older);
        }
    }
    input.log.dropped_seen = dropped;
    let start = if input.log.unfollowed {
        input.log.scroll.min(last_start)
    } else {
        last_start
    };
    if start >= last_start {
        input.log.unfollowed = false;
    }
    input.log.scroll = start;
    let following = !input.log.unfollowed;

    let shown = log_rows(
        ctx,
        notes,
        start,
        inner_height,
        usize::from(rect.width.saturating_sub(2)),
    );
    let position = if total > inner_height {
        format!(
            " {}–{}/{}{} ",
            start + 1,
            (start + inner_height).min(total),
            total,
            if following { " following" } else { "" }
        )
    } else {
        String::new()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            if notes { " log: notes " } else { " log " },
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!(
                "{position}Tab {} · q/esc close ",
                if notes { "output" } else { "notes" }
            ),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_widget(Paragraph::new(shown), inner);
}

/// What the box says when the pane cannot show the question.
const TOO_SMALL: &str = "terminal too small to ask: make it larger";

/// The narrowest box the question is asked in. Narrower, it wraps into a column nobody reads.
const MIN_CONFIRM_WIDTH: u16 = 28;

/// What the operator must always see in the question box: the question, the typed name (and a
/// mismatch) and what to press. The line saying what `y` does is the one a clipped box used to
/// lose first.
fn confirm_tail(confirm: &ConfirmView, cells: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut tail: Vec<Line> = wrap(&confirm.question, cells)
        .into_iter()
        .map(|l| Line::from(Span::styled(l, theme.style(Role::Warning))))
        .collect();
    if let Some(typed) = &confirm.typed {
        tail.push(Line::default());
        tail.push(Line::from(vec![
            Span::styled("> ", theme.style(Role::Dim)),
            Span::styled(typed.text.clone(), theme.style(Role::Text)),
            Span::styled("▏", theme.style(Role::Dim)),
        ]));
        if typed.mismatch {
            tail.push(Line::from(Span::styled(
                format!("that is not {}", typed.expected),
                theme.style(Role::Error),
            )));
        }
    }
    tail.push(Line::default());
    let hint = match confirm.kind {
        ConfirmKind::Update => "y confirms; Tab previews; else no",
        ConfirmKind::Refused => "any key closes",
        ConfirmKind::Checking | ConfirmKind::CheckingCluster => "any key cancels",
        ConfirmKind::UpdateTyped => "Enter confirms the name; Tab previews; Esc cancels",
        ConfirmKind::RebootTyped | ConfirmKind::RollbackTyped => {
            "Enter confirms the exact name; Esc cancels"
        }
        _ => "y confirms; any other key cancels",
    };
    tail.extend(
        wrap(hint, cells)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, theme.style(Role::Dim)))),
    );
    tail
}

/// The plan of an update of all, one wrapped paragraph per line of [`ConfirmView::lines`].
///
/// Never cut: a plan that does not fit is not asked (see [`draw_confirm`]), because what it skips
/// and what it rolls one at a time is what `y` agrees to.
fn confirm_plan(confirm: &ConfirmView, cells: usize, theme: &Theme) -> Vec<Line<'static>> {
    confirm
        .lines
        .iter()
        .flat_map(|line| {
            wrap(line, cells)
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    let l = if i == 0 { l } else { format!("  {l}") };
                    Line::from(Span::styled(l, theme.style(Role::Text)))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// What the checks before an update found, in `room` rows of `cells` columns.
///
/// Each sentence starts with its kind in words, so the colour is not the only thing that says
/// which is which (a monochrome terminal, a colour-blind operator), and continuation lines are
/// indented under it. What does not fit is replaced by a line saying how many are not shown;
/// refusals come first, so they are the last to go. A lockout risk that does not fit whole is
/// cut rather than dropped.
fn confirm_found(
    confirm: &ConfirmView,
    cells: usize,
    room: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let sentence = |label: &str, role: Role, lockout: bool, item: &String| {
        let text: Vec<String> = wrap(&format!("{label}: {item}"), cells)
            .into_iter()
            .enumerate()
            .map(|(i, l)| if i == 0 { l } else { format!("  {l}") })
            .collect();
        (role, lockout, text)
    };
    let found: Vec<(Role, bool, Vec<String>)> = confirm
        .refusals
        .iter()
        .map(|r| sentence("refused", Role::Error, false, r))
        // What could lock the operator out comes before the other warnings: it is cut last.
        .chain(confirm.access.iter().map(|a| {
            let role = if a.alarm { Role::Error } else { Role::Warning };
            sentence("warning", role, a.lockout, &a.text)
        }))
        .chain(
            confirm
                .warnings
                .iter()
                .map(|w| sentence("warning", Role::Warning, false, w)),
        )
        .collect();
    // One row is kept for the "…and N more" line when everything does not fit.
    let all: usize = found.iter().map(|(.., text)| text.len()).sum();
    let budget = if all > room {
        room.saturating_sub(1)
    } else {
        room
    };
    let mut lines: Vec<Line> = Vec::new();
    let mut shown = 0;
    for (role, lockout, text) in &found {
        let left = budget - lines.len();
        let cut = text.len() > left;
        if cut && (!lockout || left == 0) {
            break;
        }
        let mut text: Vec<String> = text.iter().take(left).cloned().collect();
        if cut && let Some(last) = text.last_mut() {
            while last.width() >= cells {
                last.pop();
            }
            last.push('…');
        }
        lines.extend(
            text.into_iter()
                .map(|l| Line::from(Span::styled(l, theme.style(*role)))),
        );
        shown += 1;
        if cut {
            break;
        }
    }
    let more = found.len() - shown;
    if more > 0 && lines.len() < room {
        let hidden_refusals = confirm.refusals.len().saturating_sub(shown);
        let hidden_lockouts = found[shown..].iter().filter(|(_, l, _)| *l).count();
        let (what, role) = if hidden_refusals > 0 {
            (
                format!("…and {more} more, {hidden_refusals} refused: enlarge"),
                Role::Error,
            )
        } else if hidden_lockouts > 0 {
            (
                format!("…and {more} more, {hidden_lockouts} lockout risk: enlarge"),
                Role::Error,
            )
        } else {
            (
                format!(
                    "…and {more} more warning{}",
                    if more == 1 { "" } else { "s" }
                ),
                Role::Warning,
            )
        };
        lines.push(Line::from(Span::styled(what, theme.style(role))));
    }
    lines
}

/// The question waiting for an answer, in a box of its own: a one-line prompt would cut the very
/// words that say what `y` does at 40 columns.
///
/// For an update the box carries everything the checks found, in the order that matters:
/// what **refused** it (the update cannot go ahead), then the **warnings**, then the question,
/// then what to press. A refused update says there is nothing to press but a key to close it.
///
/// Returns whether the whole question, and the line saying what `y` does, fitted. A pane too
/// small to show it is not asking anything: the box then says so, the question is not counted
/// as drawn, and no key can answer it. When the question fits but what the checks found does
/// not, the question, the typed name and the hint stay and the findings are cut: refusals
/// first, with a line saying how many are not shown.
fn draw_confirm(frame: &mut Frame, area: Rect, view: &ViewModel, ctx: &Context<'_>) -> bool {
    let Some(confirm) = &view.confirm else {
        return false;
    };
    let theme = ctx.theme;
    let width = area.width.min(78);
    let text_cells = usize::from(width.saturating_sub(4)).max(1);
    let tail = confirm_tail(confirm, text_cells, theme);
    let has_findings =
        !confirm.refusals.is_empty() || !confirm.warnings.is_empty() || !confirm.access.is_empty();
    let plan = confirm_plan(confirm, text_cells, theme);
    // The plan is shown whole or the question is not asked: one blank line follows it.
    let plan_rows = if plan.is_empty() { 0 } else { plan.len() + 1 };
    // What is left of the pane once the question, the typed name and the hint have theirs. The
    // question is "whole" only if what the checks found is shown too, or at least counted: a
    // dialog with findings and no line left for even "…and N more" would read as a clean y/N
    // question, and `y` would deploy what the warnings were about. So with findings, one spare
    // line is needed at the very least.
    let spare = usize::from(area.height).saturating_sub(2 + tail.len());
    let whole = width >= MIN_CONFIRM_WIDTH
        && tail.len() + 2 <= usize::from(area.height)
        && (!has_findings || spare >= 1)
        && spare >= plan_rows;
    let lines: Vec<Line> = if whole {
        let mut lines = plan;
        if plan_rows > 0 {
            lines.push(Line::default());
        }
        let spare = spare - plan_rows;
        // The findings get the spare lines, less one for the blank between the two parts; with
        // exactly one spare line that is the findings' (their count), and the blank goes.
        let room = if spare >= 2 { spare - 1 } else { spare };
        let mut found = confirm_found(confirm, text_cells, room, theme);
        if !found.is_empty() && spare >= 2 {
            found.push(Line::default());
        }
        lines.extend(found);
        lines.extend(tail);
        lines
    } else {
        // Not the question: a message, wrapped to what room there is.
        let cells = usize::from(area.width.saturating_sub(2)).max(1);
        wrap(TOO_SMALL, cells)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, theme.style(Role::Warning))))
            .collect()
    };
    let width = if whole { width } else { area.width };
    let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let rect = centred(area, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(Span::styled(" confirm ", theme.style(Role::Warning)))
        .border_style(theme.style(Role::Warning))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_widget(Paragraph::new(lines), inner);
    whole
}

/// The preview of what an update would restart, scrollable, its lines wrapped.
fn draw_preview(
    frame: &mut Frame,
    area: Rect,
    preview: &PreviewView,
    ui: &mut Ui,
    ctx: &Context<'_>,
) {
    let theme = ctx.theme;
    frame.render_widget(Clear, area);
    let title = format!(" would restart: {} → {} ", preview.machine, preview.system);
    let cells = usize::from(area.width.saturating_sub(2)).max(1);
    let rows: Vec<(LineKind, String)> = preview
        .lines
        .iter()
        .flat_map(|l| wrap(&l.text, cells).into_iter().map(move |t| (l.kind, t)))
        .collect();
    let height = usize::from(area.height.saturating_sub(2));
    let last_start = rows.len().saturating_sub(height.max(1));
    ui.input.preview_scroll = ui.input.preview_scroll.min(last_start);
    let start = ui.input.preview_scroll;
    let position = if rows.len() > height {
        format!(
            "{}–{}/{}  ",
            start + 1,
            (start + height).min(rows.len()),
            rows.len()
        )
    } else {
        String::new()
    };
    let update = ctx.keymap.keys_for(Action::Update).join(" ");
    let block = Block::bordered()
        .title(Span::styled(
            cut(&title, usize::from(area.width.saturating_sub(4))),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!(" {position}{update} update  q/esc close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let shown: Vec<Line> = rows
        .into_iter()
        .skip(start)
        .take(height)
        .map(|(kind, text)| {
            let role = match kind {
                LineKind::Heading => Role::Title,
                LineKind::Marked => Role::Warning,
                LineKind::Unit | LineKind::Other => Role::Text,
                LineKind::Note => Role::Dim,
            };
            Line::from(Span::styled(text, theme.style(role)))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// The package diff overlay (`d`): the selected machine's full list, scrollable.
///
/// `ui.input.diff_scroll` is clamped here, to the last page of the list, and written back:
/// the keys only add to it (`G` sets it to the maximum), so the drawing is what knows how
/// long the list is.
fn draw_diff(frame: &mut Frame, area: Rect, view: &ViewModel, ui: &mut Ui, ctx: &Context<'_>) {
    let theme = ctx.theme;
    let machine = view.selected.and_then(|i| view.report.machines.get(i));
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let mut lines = machine.map_or_else(
        || vec![(Kind::Note, "no machine selected".to_owned())],
        |m| packages::full_lines(m, view.binary_cache),
    );
    // The option diff, when the core has one for the machine shown.
    if let Some(access) = view
        .access
        .as_ref()
        .filter(|a| machine.is_some_and(|m| m.name == a.machine))
    {
        lines.push((Kind::Heading, "access".to_owned()));
        // Wrapped, not cut: the new value is at the end of the line.
        let cells = usize::from(rect.width.saturating_sub(4)).max(1);
        lines.extend(access.lines.iter().flat_map(|l| {
            let kind = if l.alarm { Kind::Alarm } else { Kind::Item };
            wrap(&l.text, cells).into_iter().map(move |t| (kind, t))
        }));
    }
    let inner_height = usize::from(rect.height.saturating_sub(2));
    let last_start = lines.len().saturating_sub(inner_height.max(1));
    ui.input.diff_scroll = ui.input.diff_scroll.min(last_start);
    let start = ui.input.diff_scroll;
    let position = if lines.len() > inner_height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + inner_height).min(lines.len()),
            lines.len()
        )
    } else {
        String::new()
    };
    let close = ctx
        .keymap
        .keys_for(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(
            || ctx.keymap.keys_for(Action::Diff).join(" "),
            |_| "q".to_owned(),
        );
    let title = format!(
        " package diff: {} ",
        machine.map_or("—", |m| m.name.as_str())
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            cut(&title, usize::from(rect.width.saturating_sub(4))),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!("{position}{close}/esc close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let width = usize::from(inner.width);
    let shown: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(inner_height)
        .map(|(kind, text)| match kind {
            Kind::Heading => Line::from(Span::styled(cut(text, width), theme.style(Role::Title))),
            Kind::Item => Line::from(Span::styled(
                format!("  {}", cut(text, width.saturating_sub(2))),
                theme.style(Role::Text),
            )),
            Kind::Note => Line::from(Span::styled(cut(text, width), theme.style(Role::Dim))),
            Kind::Alarm => Line::from(Span::styled(
                format!("  {}", cut(text, width.saturating_sub(2))),
                theme.style(Role::Error),
            )),
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// What marks a row that continues the journal line above it.
const WRAPPED: &str = "↪ ";

/// A journal line as rows of at most `width` cells, each with its gutter mark.
///
/// journalctl indents the later lines of a message, and that is all that tells them from a new
/// entry. So the indent (at most half the width) goes before every row, and every row but the
/// first is marked: only a line of journalctl's own output starts at the left edge unmarked.
fn journal_rows(line: &str, width: usize) -> Vec<(&'static str, String)> {
    let rest = line.trim_start_matches(' ');
    let indent = (line.len() - rest.len()).min(width / 2);
    let pad = " ".repeat(indent);
    if indent + rest.width() <= width {
        return vec![("", format!("{pad}{rest}"))];
    }
    let room = width.saturating_sub(indent + WRAPPED.width()).max(1);
    wrap(rest, room)
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mark = if i == 0 { "" } else { WRAPPED };
            (mark, format!("{pad}{row}"))
        })
        .collect()
}

/// The journal view (`J`): a failed unit's journal, wrapped, showing the newest first.
///
/// `ui.input.journal_back` counts rows from where reading starts (the end of a journal, the top
/// of a sentence) and is clamped here and written back.
fn draw_journal(
    frame: &mut Frame,
    area: Rect,
    journal: &JournalView,
    ui: &mut Ui,
    ctx: &Context<'_>,
) {
    use crate::journal::{self, Kind as JKind};
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let width = usize::from(rect.width.saturating_sub(2)).max(1);
    let rows: Vec<(JKind, &str, String)> = journal::lines(journal)
        .into_iter()
        .flat_map(|(kind, text)| {
            let wrapped = if kind == JKind::Entry {
                journal_rows(&text, width)
            } else {
                wrap(&text, width).into_iter().map(|r| ("", r)).collect()
            };
            wrapped.into_iter().map(move |(mark, r)| (kind, mark, r))
        })
        .collect();
    let inner_height = usize::from(rect.height.saturating_sub(2));
    let last_start = rows.len().saturating_sub(inner_height.max(1));
    ui.input.journal_back = ui.input.journal_back.min(last_start);
    // A journal is read from its newest line; a sentence, from its first row.
    let start = if journal::read_from(journal) == journal::ReadFrom::Top {
        ui.input.journal_back
    } else {
        last_start - ui.input.journal_back
    };
    let position = if inner_height > 0 && rows.len() > inner_height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + inner_height).min(rows.len()),
            rows.len()
        )
    } else {
        String::new()
    };
    let keys = |action| ctx.keymap.keys_for(action);
    let close = keys(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(|| "esc".to_owned(), |_| "q/esc".to_owned());
    let next = keys(Action::Journal)
        .into_iter()
        .next()
        .filter(|_| journal.position.is_some_and(|(_, of)| of > 1))
        .map_or_else(String::new, |k| format!("{k} next  "));
    // Ahead of the title, so that it is the unit's name that gives way when space runs out.
    let wide = rect.width >= 80;
    let flags = journal::flags(journal, wide).map_or_else(String::new, |f| format!(" {f}"));
    let short = !wide && !flags.is_empty();
    let room = usize::from(rect.width.saturating_sub(4)).saturating_sub(flags.width());
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(vec![
            Span::styled(flags, theme.style(Role::Warning)),
            Span::styled(
                cut(&format!(" {} ", journal::title(journal, short)), room),
                theme.style(Role::Title),
            ),
        ]))
        .title_bottom(Span::styled(
            format!("{position}{next}{close} close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let shown: Vec<Line> = rows
        .into_iter()
        .skip(start)
        .take(inner_height)
        .map(|(kind, mark, text)| {
            let role = match kind {
                JKind::Entry => Role::Text,
                JKind::Note => Role::Dim,
                JKind::Trouble => Role::Warning,
            };
            Line::from(vec![
                Span::styled(mark, theme.style(Role::Dim)),
                Span::styled(text, theme.style(role)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// `:journal`'s view: a line per state, and every machine's lines in order of time.
fn draw_unit_journal(
    frame: &mut Frame,
    area: Rect,
    journal: &UnitJournalView,
    ui: &mut Ui,
    ctx: &Context<'_>,
) {
    use crate::unit_journal::{self, Kind as UKind};
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let width = usize::from(rect.width.saturating_sub(2)).max(1);
    let height = usize::from(rect.height.saturating_sub(2));
    let window = unit_journal::window(journal, &mut ui.input.unit_journal, width, height, wrap);
    let position = window
        .position
        .map_or_else(String::new, |(from, to, of)| format!(" {from}–{to}/{of} "));
    let keys = |action| ctx.keymap.keys_for(action);
    let close = keys(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(|| "esc".to_owned(), |_| "q/esc".to_owned());
    let again = keys(Action::Refresh)
        .into_iter()
        .next()
        .map_or_else(String::new, |k| format!("{k} again  "));
    let waiting = journal.hosts.iter().any(|h| h.state == HostState::Waiting);
    let stop = if waiting && !ctx.keymap.binds(Key::char('x')) {
        "x stop waiting  "
    } else {
        ""
    };
    let wide = rect.width >= 80;
    // Ahead of the title, so that it is the title that gives way when space runs out.
    let lost = match (window.lost, wide) {
        (false, _) => "",
        (true, true) => " [the line at the top was dropped: nearest shown]",
        (true, false) => " [line dropped]",
    };
    let room = usize::from(rect.width.saturating_sub(4)).saturating_sub(lost.len());
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(vec![
            Span::styled(lost, theme.style(Role::Warning)),
            Span::styled(
                cut(&format!(" {} ", unit_journal::title(journal, wide)), room),
                theme.style(Role::Title),
            ),
        ]))
        .title_bottom(Span::styled(
            format!("{position}{again}{stop}{close} close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let shown: Vec<Line> = window
        .above
        .into_iter()
        .chain(window.rows)
        .map(|row| {
            let role = match row.kind {
                UKind::Entry => Role::Text,
                UKind::Note => Role::Dim,
                UKind::Trouble => Role::Warning,
            };
            Line::from(vec![
                Span::styled(row.lead, theme.style(Role::Dim)),
                Span::styled(row.text, theme.style(role)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// [`wrap`] that keeps a line's leading spaces, on every row it takes: a file's line is told
/// from a generator's by its indent.
fn indented(text: &str, width: usize) -> Vec<String> {
    let body = text.trim_start_matches(' ');
    let pad = &text[..(text.len() - body.len()).min(width.saturating_sub(1))];
    wrap(body, width - pad.len())
        .into_iter()
        .map(|row| format!("{pad}{row}"))
        .collect()
}

/// The history view (`H`): a machine's timeline and generations, wrapped, read from the top.
fn draw_history(
    frame: &mut Frame,
    area: Rect,
    history: &HistoryView,
    ui: &mut Ui,
    ctx: &Context<'_>,
) {
    use crate::history::{self, Kind as HKind};
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let width = usize::from(rect.width.saturating_sub(2)).max(1);
    let rows: Vec<(HKind, String)> = history::lines_with(history, ui.input.history_cursor)
        .into_iter()
        .flat_map(|(kind, text)| indented(&text, width).into_iter().map(move |r| (kind, r)))
        .collect();
    let inner_height = usize::from(rect.height.saturating_sub(2));
    let last_start = rows.len().saturating_sub(inner_height.max(1));
    // Where the other section starts, as far as the view can scroll.
    ui.input.history_jump = rows
        .iter()
        .position(|(kind, _)| *kind == HKind::Section)
        .map_or(0, |row| row.min(last_start));
    let jumps = ctx.keymap.keys_for(Action::Detail);
    let jump = jumps
        .iter()
        .find(|k| *k == "tab")
        .or_else(|| jumps.first())
        .map_or_else(String::new, |k| format!("{k} section  "));
    // A moved cursor is brought onto the screen; scrolling alone never moves it.
    if std::mem::take(&mut ui.input.history_follow)
        && let Some(at) = rows.iter().position(|(kind, _)| *kind == HKind::Cursor)
    {
        let height = inner_height.max(1);
        if at < ui.input.history_scroll {
            ui.input.history_scroll = at;
        } else if at >= ui.input.history_scroll + height {
            ui.input.history_scroll = at + 1 - height;
        }
    }
    ui.input.history_scroll = ui.input.history_scroll.min(last_start);
    let start = ui.input.history_scroll;
    let position = if inner_height > 0 && rows.len() > inner_height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + inner_height).min(rows.len()),
            rows.len()
        )
    } else {
        String::new()
    };
    let close = ctx
        .keymap
        .keys_for(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(|| "esc".to_owned(), |_| "q/esc".to_owned());
    let room = usize::from(rect.width.saturating_sub(4));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            cut(&format!(" {} ", history::title(history)), room),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!("{position}{jump}{close} close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let shown: Vec<Line> = rows
        .into_iter()
        .skip(start)
        .take(inner_height)
        .map(|(kind, text)| {
            let role = match kind {
                HKind::Heading | HKind::Section | HKind::Cursor => Role::Title,
                HKind::Row => Role::Text,
                HKind::Note => Role::Dim,
                HKind::Trouble => Role::Warning,
            };
            Line::from(Span::styled(text, theme.style(role)))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// The inputs view (`:inputs`): over the list, read from the top.
fn draw_inputs(frame: &mut Frame, area: Rect, view: &InputsView, ui: &mut Ui, ctx: &Context<'_>) {
    use crate::inputs::{self, Kind as IKind};
    let theme = ctx.theme;
    // A low terminal gives up the margin and then the frame, so that there are still lines.
    let margin = u16::from(area.height >= 8);
    let rect = Rect {
        x: area.x + 1,
        y: area.y + margin,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2 * margin),
    };
    frame.render_widget(Clear, rect);
    let framed = rect.height >= 3;
    let width = usize::from(rect.width.saturating_sub(2)).max(1);
    let height = usize::from(rect.height.saturating_sub(if framed { 2 } else { 0 }));
    let lines = inputs::lines(view, width, wrap);
    let last_start = lines.len().saturating_sub(height.max(1));
    ui.input.inputs_scroll = ui.input.inputs_scroll.min(last_start);
    let start = ui.input.inputs_scroll;
    let position = if lines.len() > height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + height).min(lines.len()),
            lines.len()
        )
    } else {
        String::new()
    };
    let keys = |action| ctx.keymap.keys_for(action);
    let close = keys(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(|| "esc".to_owned(), |_| "q/esc".to_owned());
    let again = keys(Action::Refresh)
        .into_iter()
        .next()
        .map_or_else(String::new, |k| format!("{k} again  "));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            cut(
                &format!(" {} ", inputs::title(view)),
                usize::from(rect.width.saturating_sub(4)),
            ),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!("{position}{again}{close} close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = if framed {
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        inner
    } else {
        rect
    };
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(start)
        .take(height)
        .map(|(kind, text)| {
            let role = match kind {
                IKind::Row => Role::Text,
                IKind::Note => Role::Dim,
                IKind::Trouble => Role::Warning,
            };
            Line::from(Span::styled(text, theme.style(role)))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// The runners tab (`R`): over the list, like the diff. Read-only; scrolled by the same keys.
fn draw_runners(frame: &mut Frame, area: Rect, view: &ViewModel, ui: &mut Ui, ctx: &Context<'_>) {
    use crate::runners::{self, Kind as RKind};
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let inner_width = usize::from(rect.width.saturating_sub(2));
    let lines = runners::lines(&view.report, inner_width);
    let inner_height = usize::from(rect.height.saturating_sub(2));
    let last_start = lines.len().saturating_sub(inner_height.max(1));
    ui.input.runners_scroll = ui.input.runners_scroll.min(last_start);
    let start = ui.input.runners_scroll;
    let position = if lines.len() > inner_height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + inner_height).min(lines.len()),
            lines.len()
        )
    } else {
        String::new()
    };
    let close = ctx
        .keymap
        .keys_for(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(
            || ctx.keymap.keys_for(Action::Runners).join(" "),
            |_| "q".to_owned(),
        );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            cut(
                &format!(" {} ", runners::title(&view.report)),
                usize::from(rect.width.saturating_sub(4)),
            ),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!("{position}{close}/esc close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let width = usize::from(inner.width);
    let shown: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(inner_height)
        .map(|(kind, text)| {
            let role = match kind {
                RKind::Heading => Role::Title,
                RKind::Ok => Role::Text,
                RKind::Warn => Role::Warning,
                RKind::Red => Role::Error,
                RKind::Note => Role::Dim,
            };
            Line::from(Span::styled(cut(text, width), theme.style(role)))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// The vars tab (`v`): over the list, wrapped, scrolled by the same keys. Read-only.
fn draw_vars(frame: &mut Frame, area: Rect, vars: &VarsView, ui: &mut Ui, ctx: &Context<'_>) {
    use crate::vars::{self, Kind as VKind};
    let theme = ctx.theme;
    let rect = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    frame.render_widget(Clear, rect);
    let width = usize::from(rect.width.saturating_sub(2)).max(1);
    let rows: Vec<(VKind, String)> = vars::lines(vars)
        .into_iter()
        .flat_map(|(kind, text)| indented(&text, width).into_iter().map(move |r| (kind, r)))
        .collect();
    let inner_height = usize::from(rect.height.saturating_sub(2));
    let last_start = rows.len().saturating_sub(inner_height.max(1));
    ui.input.vars_scroll = ui.input.vars_scroll.min(last_start);
    let start = ui.input.vars_scroll;
    let position = if rows.len() > inner_height {
        format!(
            " {}–{}/{} ",
            start + 1,
            (start + inner_height).min(rows.len()),
            rows.len()
        )
    } else {
        String::new()
    };
    let keys = |action| ctx.keymap.keys_for(action);
    let close = keys(Action::Quit)
        .into_iter()
        .find(|k| k == "q")
        .map_or_else(|| "esc".to_owned(), |_| "q/esc".to_owned());
    let again = keys(Action::Refresh)
        .into_iter()
        .next()
        .map_or_else(String::new, |k| format!("{k} again  "));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            cut(
                &format!(" vars: {} ", vars.machine),
                usize::from(rect.width.saturating_sub(4)),
            ),
            theme.style(Role::Title),
        ))
        .title_bottom(Span::styled(
            format!("{position}{again}{close} close "),
            theme.style(Role::Dim),
        ))
        .border_style(theme.style(Role::Dim))
        .style(theme.base());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let shown: Vec<Line> = rows
        .into_iter()
        .skip(start)
        .take(inner_height)
        .map(|(kind, text)| {
            let role = match kind {
                VKind::Summary => Role::Title,
                VKind::Ok => Role::Text,
                VKind::Trouble => Role::Warning,
                VKind::Note => Role::Dim,
            };
            Line::from(Span::styled(text, theme.style(role)))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// `ACT` or `OBSERVE`: the status bar's first word.
const fn mode_label(view: &ViewModel) -> &'static str {
    match view.mode {
        Mode::Observe => "OBSERVE",
        Mode::Act => "ACT",
    }
}

/// What a run of `U` or `:update` is doing, or how it ended: `update all: 2/6 over, luna updating`.
fn roll_text(r: &auspex_core::RollView) -> String {
    use auspex_core::{RollState, RollStatus};
    let over = format!("{}/{}", r.finished(), r.machines.len());
    match r.status {
        RollStatus::Ended => {
            let count =
                |f: fn(&RollState) -> bool| r.machines.iter().filter(|m| f(&m.state)).count();
            let bad = count(|s| matches!(s, RollState::Failed(_)));
            let refused = count(|s| matches!(s, RollState::Refused(_)));
            let skipped = count(|s| matches!(s, RollState::Skipped(_)));
            let cancelled = count(|s| *s == RollState::Cancelled);
            let mut text = format!(
                "{}: ended, {} done",
                r.what,
                count(|s| *s == RollState::Done)
            );
            for (n, what) in [
                (bad, "failed"),
                (refused, "refused"),
                (skipped, "skipped"),
                (cancelled, "cancelled"),
            ] {
                if n > 0 {
                    let _ = write!(text, ", {n} {what}");
                }
            }
            text
        }
        status => {
            let doing: Vec<String> = r
                .machines
                .iter()
                .filter(|m| !m.state.ended() && m.state != RollState::Queued)
                .map(|m| format!("{} {}", m.name, m.state.word()))
                .collect();
            let stopping = if status == RollStatus::Stopping {
                ", stopping"
            } else {
                ""
            };
            format!("{}: {over} over{stopping}: {}", r.what, doing.join(", "))
        }
    }
}

/// What the action is doing, or how it ended: `update luna: running`.
fn action_text(a: &ActionView) -> String {
    let what = match &a.status {
        ActionStatus::Running => "running".to_owned(),
        ActionStatus::Stopping => "stopping".to_owned(),
        ActionStatus::Ended(end) => match end.exit_code {
            Some(code) if end.result != ActionResult::Succeeded => {
                format!("{} (exit {code})", end.result.label())
            }
            _ => end.result.label().to_owned(),
        },
    };
    format!("{} {}: {what}", a.kind.label(), a.machine)
}
