//! Keys to core events: counts, two-key sequences, the `/` and `:` prompts, and what Esc
//! closes first.
//!
//! Pure: [`Input::key`] takes a key and what is on screen, and returns the core events to send
//! and what changed in the shell's own state. No terminal, so `tests/keys.rs` drives it
//! directly.
//!
//! Esc's precedence, first that applies: a prompt is cancelled; the help overlay closes; the
//! package diff closes; the log closes; the narrow layout's detail view closes; a half-typed count or sequence is
//! dropped; an offer to roll back is dismissed. Only then is Esc an ordinary key (by default, quit).

use std::time::Duration;

use auspex_core::{ConfirmKind, Event, InspectEvent, Mode, Phase, ViewModel};
use auspex_domain::journals::{Since, unit_of_word};
use auspex_domain::text::sanitize_line;
use crossterm::event::KeyCode;

use crate::journal::ReadFrom;
use crate::keymap::{Action, Key, Keymap, Lookup};

/// How soon a second refresh may restart a machine list that is still being read.
///
/// A refresh this soon after the last one started, while its machine list is still being
/// read, is dropped: holding `r` must not start a `nix` per key repeat. Later, it goes
/// through and restarts a list that hangs.
pub const MIN_RESTART: Duration = Duration::from_secs(2);

/// The largest count accepted; more digits are ignored, as vim caps a count.
pub const MAX_COUNT: usize = 99_999;

/// A prompt being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    /// `/`: each keystroke searches (incremental, as vim's `incsearch`).
    Search {
        /// What has been typed.
        input: String,
        /// The query before the prompt opened, restored on Esc.
        previous: String,
        /// The machine under the cursor before the prompt opened, restored when what was
        /// typed turns out to be a filter.
        origin: Option<String>,
    },
    /// `:`.
    Command {
        /// What has been typed.
        input: String,
    },
}

/// The Log tab'"'"'s scroll state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogTab {
    /// Shows the adapters'"'"' notes instead of the actions'"'"' output (Tab).
    pub notes: bool,
    /// The first visible row. Written back by the drawing every frame, so the keys scroll from
    /// where the operator is looking, whether or not the tab was following.
    pub scroll: usize,
    /// The operator scrolled up: the tab stays where it is instead of following the tail.
    /// Cleared by `G`, and by the drawing when the view reaches the end again.
    pub unfollowed: bool,
    /// The action output'"'"'s dropped-line count when `scroll` was last drawn: a scrolled-up view
    /// moves back by what was dropped since, so it keeps showing the same lines.
    pub dropped_seen: u64,
}

/// The shell's own interaction state (the core keeps selection, search and help).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per overlay that can be open: the log, the diff, the runners and the narrow layout's detail"
)]
pub struct Input {
    /// A count being typed (`5` of `5j`).
    pub count: Option<usize>,
    /// The first key of a two-key sequence (`g` of `gg`).
    pub pending: Vec<Key>,
    /// The open prompt.
    pub prompt: Option<Prompt>,
    /// The narrow layout's detail view.
    pub detail_open: bool,
    /// The log overlay.
    pub log_open: bool,
    /// The package diff overlay (`d`): the selected machine's full list of changes.
    pub diff_open: bool,
    /// Its first visible line. Only ever set by keys; the drawing clamps it to the list (and
    /// writes the clamped value back), so `G` can say "the end" without knowing how long it is.
    pub diff_scroll: usize,
    /// The runners tab (`R`): every runner the forges list. Read-only, like the diff.
    pub runners_open: bool,
    /// Its first visible line, set and clamped as [`Self::diff_scroll`] is.
    pub runners_scroll: usize,
    /// The first visible line of the inputs view (`:inputs`). Whether it is open is the core's
    /// ([`Screen::inputs`]); the drawing clamps it, as it does the other scrolls.
    pub inputs_scroll: usize,
    /// How many rows the journal view (`J`) is scrolled up from its newest line; 0 follows the
    /// end. Whether the view is open is the core's ([`Screen::journal`]). The drawing
    /// clamps it, as it does the other scrolls.
    pub journal_back: usize,
    /// Where `:journal`'s view is read. Whether it is open is the core's
    /// ([`Screen::unit_journal`]).
    pub unit_journal: crate::unit_journal::Scroll,
    /// The first visible line of the history view (`H`). Whether it is open is the core's
    /// ([`Screen::history`]); the drawing clamps it, as it does the other scrolls.
    pub history_scroll: usize,
    /// The first visible row of the restart preview, set and clamped as [`Self::history_scroll`]
    /// is.
    pub preview_scroll: usize,
    /// The machine of the preview last drawn: the one `u` there updates.
    pub preview_of: String,
    /// Where the history view's second section starts, as the last frame drew it.
    pub history_jump: usize,
    /// The vars tab's first visible row, set and clamped as [`Self::diff_scroll`] is. Whether
    /// the tab is open is the core's ([`Screen::vars`]).
    pub vars_scroll: usize,
    /// What is typed and scrolled in the config inspector (`i`); whether it is open is the
    /// core's ([`Screen::inspector`]).
    pub inspector: crate::inspector::Inspector,
    /// The history view's keys move the cursor over the generations, not the view.
    pub history_cursor: bool,
    /// The next frame scrolls the history view so the cursor is on it.
    pub history_follow: bool,
    /// The Log tab's own state: which text, and where it is scrolled to.
    pub log: LogTab,
    /// The machine under the cursor, as [`crate::ui::Ui::key`] last saw it.
    pub under_cursor: Option<String>,
    /// A one-line message for the prompt row (an unknown command), until the next key.
    pub message: Option<String>,
}

/// What is on screen, as far as a key's meaning depends on it.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each says whether one thing is open, as the view does"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    /// The core's help overlay is open.
    pub help_open: bool,
    /// The core's journal view, when it is open, and where it is read from. From the view the key
    /// acts on, not from the last frame drawn, which may be of another state.
    pub journal: Option<ReadFrom>,
    /// The core's `:journal` view is open.
    pub unit_journal: bool,
    /// The core's inputs view is open.
    pub inputs: bool,
    /// How long ago that view last asked, while some machine has not answered.
    pub unit_asking_for: Option<Duration>,
    /// The core's history view is open.
    pub history: bool,
    /// The core's vars tab is open.
    pub vars: bool,
    /// The core's config inspector is open: it takes every key.
    pub inspector: bool,
    /// Its panel saying where a value was set is open.
    pub panel: bool,
    /// The core's restart preview is open, over everything else: it takes every key.
    pub preview: bool,
    /// An offer to roll back is on screen.
    pub offer: bool,
    /// The list's visible height in rows, for half pages.
    pub page: usize,
    /// How many rows the current search matches, so `99999n` costs at most that many steps.
    pub matches: usize,
    /// How long the current refresh has been reading its machine list, or `None` when it
    /// is not reading it.
    pub listing_for: Option<Duration>,
    /// How many rows the list has: no count needs to move further than that.
    pub rows: usize,
    /// The filter shows no machine: keys of one machine do nothing.
    pub nothing_shown: bool,
    /// Act mode is on.
    pub act: bool,
    /// A question is open, and which: every key answers it.
    pub confirm: Option<ConfirmKind>,
}

impl Screen {
    /// What `view` shows, with the list `page` rows high, `since_refresh` after the current
    /// refresh started.
    #[must_use]
    pub fn from_view(view: &ViewModel, page: usize, since_refresh: Duration) -> Self {
        Self {
            help_open: view.help_open,
            journal: view.journal.as_ref().map(crate::journal::read_from),
            unit_journal: view.unit_journal.is_some(),
            inputs: view.inputs.is_some(),
            // Set by the one that knows when it asked ([`crate::ui::Ui::key`]).
            unit_asking_for: None,
            history: view.history.is_some(),
            vars: view.vars.is_some(),
            inspector: view.inspector.is_some(),
            panel: view.inspector.as_ref().is_some_and(|i| i.panel.is_some()),
            preview: view.preview.is_some(),
            offer: view.offers.iter().any(|o| !view.hides(&o.machine)),
            page,
            matches: view.search.as_ref().map_or(0, |s| s.matches.len()),
            listing_for: (view.refresh.phase == Phase::ListingMachines).then_some(since_refresh),
            rows: view.report.machines.len(),
            nothing_shown: view.nothing_shown(),
            act: view.mode == Mode::Act,
            confirm: view.confirm.as_ref().map(|c| c.kind),
        }
    }
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

/// What Esc closes of the core's views, the topmost first.
const fn core_view_closed(screen: Screen) -> Option<Event> {
    if screen.preview {
        Some(Event::PreviewClosed)
    } else if screen.help_open {
        Some(Event::CloseHelp)
    } else if screen.journal.is_some() {
        Some(Event::JournalClose)
    } else if screen.unit_journal {
        Some(Event::UnitJournalClose)
    } else if screen.inputs {
        Some(Event::InputsClose)
    } else if screen.history {
        Some(Event::HistoryClose)
    } else if screen.vars {
        Some(Event::VarsClose)
    } else {
        None
    }
}

/// `x` in `:journal`'s view, unless the operator bound it to something.
fn stops_waiting(key: Key, screen: Screen, keymap: &Keymap) -> bool {
    screen.unit_journal
        && !screen.preview
        && !screen.help_open
        && key == Key::char('x')
        && !keymap.binds(key)
}

/// A key in a typed confirmation: Esc and Ctrl-C cancel, Enter submits, Backspace deletes, a
/// printable character is typed. Anything else is nothing: no key may confirm by accident.
fn typed_confirmation_key(key: Key) -> Vec<Event> {
    if key == Key::plain(KeyCode::Esc) || key == Key::ctrl('c') {
        return vec![Event::ConfirmAnswer(false)];
    }
    if key == Key::plain(KeyCode::Enter) {
        return vec![Event::ConfirmSubmit];
    }
    if key == Key::plain(KeyCode::Backspace) {
        return vec![Event::ConfirmBackspace];
    }
    key.text().map(Event::ConfirmChar).into_iter().collect()
}

impl Input {
    /// Text is being typed, into a prompt or the inspector's filter.
    #[must_use]
    pub const fn typing(&self, inspector_open: bool) -> bool {
        self.prompt.is_some() || (inspector_open && self.inspector.typing)
    }

    /// Handles one key. Returns the core events to send, in order.
    pub fn key(
        &mut self,
        key: Key,
        screen: Screen,
        keymap: &Keymap,
        current_query: &str,
    ) -> Vec<Event> {
        self.message = None;
        // A question is open: every key answers it, and only `y` is a yes. Nothing else may
        // act while it is open (a key that moved the list or started a refresh would act
        // unseen behind it). Ctrl-C is also a yes to the quit question, so the first Ctrl-C
        // asks, the second stops the action and quits, and a third (the core's `Quit` while
        // it is stopping) forces.
        if let Some(kind) = screen.confirm {
            return self.confirm_key(kind, key);
        }
        // A preview that opens by itself waits for a half-typed prompt or filter.
        let mut screen = screen;
        screen.preview &= !self.typing(screen.inspector);
        if screen.inspector && !screen.preview {
            self.inspector.panel = screen.panel;
            return self.inspector_key(key, keymap);
        }
        // Nothing is shown, so a detail view opened before is not drawn and not there to close.
        if screen.nothing_shown {
            self.detail_open = false;
        }
        if let Some(prompt) = self.prompt.take() {
            return self.prompt_key(prompt, key, screen);
        }
        let esc = key == Key::plain(KeyCode::Esc);
        if esc {
            if let Some(event) = core_view_closed(screen) {
                return vec![event];
            }
            if self.diff_open {
                self.diff_open = false;
                return vec![Event::AccessViewClosed];
            }
            if self.runners_open {
                self.runners_open = false;
                return Vec::new();
            }
            if self.log_open {
                self.log_open = false;
                return Vec::new();
            }
            if self.detail_open {
                self.detail_open = false;
                return Vec::new();
            }
            if self.count.is_some() || !self.pending.is_empty() {
                self.count = None;
                self.pending.clear();
                return Vec::new();
            }
            if screen.offer && !screen.help_open {
                return vec![Event::OfferDismiss];
            }
        }
        if stops_waiting(key, screen, keymap) {
            self.count = None;
            self.pending.clear();
            return vec![Event::UnitJournalStop];
        }
        // A digit is a count unless the keymap binds it (and `0` only continues one).
        if self.pending.is_empty()
            && !keymap.binds(key)
            && let Some(d) = key.text().and_then(|c| c.to_digit(10))
            && (d != 0 || self.count.is_some())
        {
            let next = self.count.unwrap_or(0).saturating_mul(10) + d as usize;
            self.count = Some(next.min(MAX_COUNT));
            return Vec::new();
        }
        let mut keys = std::mem::take(&mut self.pending);
        keys.push(key);
        let action = match keymap.lookup(&keys) {
            Lookup::Prefix => {
                self.pending = keys;
                return Vec::new();
            }
            Lookup::None => {
                self.count = None;
                return Vec::new();
            }
            Lookup::Action(a) => a,
        };
        let count = self.count.take();
        // Over the diff overlay a plain quit key (`q`, Esc by default) closes it; a quit key
        // that is a control chord (`ctrl-c` by default) still quits, as it does from help. It
        // is the keymap's own Quit binding either way, so a rebound or unbound chord follows.
        if (self.diff_open
            || self.log_open
            || self.runners_open
            || screen.journal.is_some()
            || screen.unit_journal
            || screen.inputs
            || screen.history
            || screen.vars
            || screen.preview)
            && action == Action::Quit
            && key.ctrl
        {
            return vec![Event::Quit];
        }
        if screen.help_open && !screen.preview && !matches!(action, Action::Help | Action::Quit) {
            // The overlay covers the list; keys that move it would act unseen.
            return Vec::new();
        }
        self.action(action, count, screen, keymap, current_query)
    }

    /// A key while a question is open: every one answers it, but Tab in an update's.
    fn confirm_key(&mut self, kind: ConfirmKind, key: Key) -> Vec<Event> {
        self.count = None;
        self.pending.clear();
        self.inspector.forget_pending();
        self.prompt = None;
        // Not a character a name can have, so it is free in a typed confirmation too.
        if matches!(kind, ConfirmKind::Update | ConfirmKind::UpdateTyped)
            && key == Key::plain(KeyCode::Tab)
        {
            self.preview_scroll = 0;
            return vec![Event::PreviewAsked];
        }
        // A typed confirmation takes text, so its keys are not "y or anything": every
        // character goes to the core, which keeps only what a machine name can contain,
        // and only Enter with the exact name confirms.
        if matches!(
            kind,
            ConfirmKind::UpdateTyped | ConfirmKind::RebootTyped | ConfirmKind::RollbackTyped
        ) {
            return typed_confirmation_key(key);
        }
        let yes = matches!(key.text(), Some('y' | 'Y'))
            || (kind == ConfirmKind::Quit && key == Key::ctrl('c'));
        vec![Event::ConfirmAnswer(yes)]
    }

    /// A key while the inspector is open, which takes them all.
    fn inspector_key(&mut self, key: Key, keymap: &Keymap) -> Vec<Event> {
        let events = self.inspector.key(key, keymap);
        // `J`, `H` and `v` open over it: from their top, as from the list.
        for event in &events {
            match event {
                Event::Journal => self.journal_back = 0,
                Event::History => self.history_scroll = 0,
                Event::Vars => self.vars_scroll = 0,
                _ => {}
            }
        }
        events
    }

    fn action(
        &mut self,
        action: Action,
        count: Option<usize>,
        screen: Screen,
        keymap: &Keymap,
        current_query: &str,
    ) -> Vec<Event> {
        let n = count.unwrap_or(1);
        let half = screen.page.max(1);
        if screen.preview {
            return self.preview_action(action, n, half);
        }
        if let Some(from) = screen.journal {
            return self.journal_action(action, n, half, from == ReadFrom::Top);
        }
        if screen.unit_journal {
            return self.unit_journal_action(action, n, half, screen);
        }
        if screen.inputs {
            return self.inputs_action(action, n, half);
        }
        if screen.history {
            return self.history_action(action, n, half, screen, keymap);
        }
        if screen.vars {
            return self.vars_action(action, n, half);
        }
        if let Some(events) = self.overlay_action(action, n, half) {
            return events;
        }
        match action {
            Action::Act => vec![Event::ToggleAct],
            // Observe mode: the key does nothing but say why. The core refuses too (it is the
            // one that must), but only this layer knows which key the operator bound to act.
            Action::Update
            | Action::UpdateAll
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
                if !screen.act =>
            {
                self.act_is_off(keymap);
                Vec::new()
            }
            Action::Rollback => vec![Event::Rollback],
            Action::Update => vec![Event::UpdateSelected],
            Action::UpdateAll => vec![Event::UpdateAll],
            Action::Build => vec![Event::BuildSelected],
            Action::Shell => vec![Event::ShellSelected],
            Action::Reboot => vec![Event::RebootSelected],
            Action::Freeze => vec![Event::ToggleFreeze],
            Action::Down => vec![Event::MoveDown(n)],
            Action::Up => vec![Event::MoveUp(n)],
            // Counted: `n` half pages as one move of `n * max(page / 2, 1)` rows (the core's
            // half page), not `n` events (review finding 6, C6) nor one half page of `page * n`
            // rows, which rounded differently (N5). No further than the rows there are.
            Action::HalfPageDown if count.is_some() => vec![Event::MoveDown(half_pages(n, screen))],
            Action::HalfPageUp if count.is_some() => vec![Event::MoveUp(half_pages(n, screen))],
            Action::HalfPageDown => vec![Event::HalfPageDown(half)],
            Action::HalfPageUp => vec![Event::HalfPageUp(half)],
            Action::Top | Action::Bottom if count.is_some() => {
                vec![Event::MoveTop, Event::MoveDown(n.saturating_sub(1))]
            }
            Action::Top => vec![Event::MoveTop],
            Action::Bottom => vec![Event::MoveBottom],
            Action::SearchNext => vec![Event::SearchNext; steps(n, screen.matches)],
            Action::SearchPrevious => vec![Event::SearchPrevious; steps(n, screen.matches)],
            Action::Search => {
                self.prompt = Some(Prompt::Search {
                    input: String::new(),
                    previous: current_query.to_owned(),
                    origin: self.under_cursor.clone(),
                });
                Vec::new()
            }
            Action::Command => {
                self.prompt = Some(Prompt::Command {
                    input: String::new(),
                });
                Vec::new()
            }
            Action::Refresh => self.refresh(screen),
            Action::Help => vec![Event::ToggleHelp],
            // Every other key of one machine is refused by the core, which has none selected.
            Action::Diff | Action::Detail if screen.nothing_shown => Vec::new(),
            Action::Detail => {
                self.detail_open = !self.detail_open;
                Vec::new()
            }
            Action::Log => {
                self.log_open = !self.log_open;
                Vec::new()
            }
            Action::Diff => {
                self.diff_open = true;
                self.diff_scroll = 0;
                vec![Event::AccessViewOpened]
            }
            Action::Runners => {
                self.runners_open = true;
                self.runners_scroll = 0;
                Vec::new()
            }
            Action::Journal | Action::History | Action::Vars | Action::Inspect => {
                self.open_view(action)
            }
            Action::Quit => vec![Event::Quit],
        }
    }

    /// What an action does in one of the shell's own overlays, when one is open.
    fn overlay_action(&mut self, action: Action, n: usize, half: usize) -> Option<Vec<Event>> {
        if self.diff_open {
            Some(self.diff_action(action, n, half))
        } else if self.runners_open {
            Some(self.runners_action(action, n, half))
        } else if self.log_open {
            Some(self.log_action(action, n, half))
        } else {
            None
        }
    }

    /// `J`, `H`, `v` and `i`: views of one machine, opened from the list or from one another. The
    /// core closes the one that was open.
    fn open_view(&mut self, action: Action) -> Vec<Event> {
        match action {
            Action::Journal => {
                self.journal_back = 0;
                vec![Event::Journal]
            }
            Action::History => {
                self.history_scroll = 0;
                self.history_jump = 0;
                self.history_cursor = false;
                vec![Event::History]
            }
            Action::Inspect => {
                self.inspector.reset();
                vec![Event::Inspect(InspectEvent::Open)]
            }
            _ => {
                self.vars_scroll = 0;
                vec![Event::Vars]
            }
        }
    }

    /// What an action does while the vars tab is open: scroll it, ask again, or close it.
    /// Nothing else, as for the diff: the tab covers the list.
    fn vars_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        match action {
            Action::Quit | Action::Vars => return vec![Event::VarsClose],
            Action::Journal | Action::History | Action::Inspect => return self.open_view(action),
            Action::Refresh => {
                self.vars_scroll = 0;
                return vec![Event::Vars];
            }
            Action::Down => self.vars_scroll = self.vars_scroll.saturating_add(n),
            Action::Up => self.vars_scroll = self.vars_scroll.saturating_sub(n),
            Action::HalfPageDown => self.vars_scroll = self.vars_scroll.saturating_add(step),
            Action::HalfPageUp => self.vars_scroll = self.vars_scroll.saturating_sub(step),
            Action::Top => self.vars_scroll = 0,
            Action::Bottom => self.vars_scroll = usize::MAX,
            Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Help
            | Action::Command
            | Action::Detail
            | Action::Log
            | Action::Diff
            | Action::Runners
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
            | Action::Freeze => {}
        }
        Vec::new()
    }

    /// What an action does while the inputs view is open: scroll it, read again, or close it.
    /// Nothing else reaches what it covers.
    fn inputs_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        match action {
            Action::Quit => return vec![Event::InputsClose],
            Action::Refresh => return self.open_inputs(),
            Action::Down => self.inputs_scroll = self.inputs_scroll.saturating_add(n),
            Action::Up => self.inputs_scroll = self.inputs_scroll.saturating_sub(n),
            Action::HalfPageDown => self.inputs_scroll = self.inputs_scroll.saturating_add(step),
            Action::HalfPageUp => self.inputs_scroll = self.inputs_scroll.saturating_sub(step),
            Action::Top => self.inputs_scroll = 0,
            Action::Bottom => self.inputs_scroll = usize::MAX,
            _ => {}
        }
        Vec::new()
    }

    /// `:inputs`, and `r` in its view: read, and show it from the top.
    fn open_inputs(&mut self) -> Vec<Event> {
        self.inputs_scroll = 0;
        vec![Event::Inputs]
    }

    /// What an action does while the journal view is open: scroll it, go to the next failed
    /// unit, or close it. Nothing else, as for the diff.
    fn journal_action(
        &mut self,
        action: Action,
        n: usize,
        half: usize,
        from_top: bool,
    ) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        // A sentence is counted from its top, not from the end, so up and down swap.
        let action = match action {
            Action::Up if from_top => Action::Down,
            Action::Down if from_top => Action::Up,
            Action::HalfPageUp if from_top => Action::HalfPageDown,
            Action::HalfPageDown if from_top => Action::HalfPageUp,
            Action::Top if from_top => Action::Bottom,
            Action::Bottom if from_top => Action::Top,
            other => other,
        };
        match action {
            Action::Quit => return vec![Event::JournalClose],
            // Again: the next failed unit. The others open over it.
            Action::Journal | Action::History | Action::Vars | Action::Inspect => {
                return self.open_view(action);
            }
            Action::Up => self.journal_back = self.journal_back.saturating_add(n),
            Action::Down => self.journal_back = self.journal_back.saturating_sub(n),
            Action::HalfPageUp => self.journal_back = self.journal_back.saturating_add(step),
            Action::HalfPageDown => self.journal_back = self.journal_back.saturating_sub(step),
            Action::Top => self.journal_back = usize::MAX,
            Action::Bottom => self.journal_back = 0,
            Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Refresh
            | Action::Help
            | Action::Command
            | Action::Detail
            | Action::Log
            | Action::Diff
            | Action::Runners
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
            | Action::Freeze => {}
        }
        Vec::new()
    }

    /// What an action does while `:journal`'s view is open: scroll it, ask again, or close it.
    /// Nothing else reaches what it covers.
    fn unit_journal_action(
        &mut self,
        action: Action,
        n: usize,
        half: usize,
        screen: Screen,
    ) -> Vec<Event> {
        let rows = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let step = rows(n.saturating_mul(half / 2).max(1));
        let scroll = &mut self.unit_journal;
        let by = match action {
            Action::Quit => return vec![Event::UnitJournalClose],
            // The guard of the list's refresh: a held key would otherwise start and kill six
            // ssh per repeat, each perhaps asking the agent again.
            Action::Refresh if screen.unit_asking_for.is_some_and(|d| d < MIN_RESTART) => {
                self.message =
                    Some("still asking; press again in a moment to start over".to_owned());
                return Vec::new();
            }
            Action::Refresh => return vec![Event::UnitJournalAgain],
            Action::Up => -rows(n),
            Action::Down => rows(n),
            Action::HalfPageUp => -step,
            Action::HalfPageDown => step,
            Action::Top => -i64::MAX,
            Action::Bottom => {
                scroll.anchor = None;
                scroll.moved = 0;
                return Vec::new();
            }
            _ => return Vec::new(),
        };
        scroll.moved = scroll.moved.saturating_add(by);
        Vec::new()
    }

    fn act_is_off(&mut self, keymap: &Keymap) {
        let key = keymap
            .keys_for(Action::Act)
            .into_iter()
            .next()
            .unwrap_or_else(|| "unbound".to_owned());
        self.message = Some(format!("act mode is off ({key})"));
    }

    /// What an action does while the history view is open: scroll it, read it again, or close
    /// it. Nothing else, as for the diff.
    fn history_action(
        &mut self,
        action: Action,
        n: usize,
        half: usize,
        screen: Screen,
        keymap: &Keymap,
    ) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        if self.history_cursor {
            let rows = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
            let by = match action {
                Action::Down => Some(rows(n)),
                Action::Up => Some(-rows(n)),
                Action::HalfPageDown => Some(rows(step)),
                Action::HalfPageUp => Some(-rows(step)),
                Action::Top => Some(i64::MIN),
                Action::Bottom => Some(i64::MAX),
                _ => None,
            };
            if let Some(by) = by {
                self.history_follow = true;
                return vec![Event::HistoryCursor(by)];
            }
        }
        match action {
            Action::Quit => return vec![Event::HistoryClose],
            // Again: read it again. The others open over it.
            Action::Journal | Action::History | Action::Vars | Action::Inspect => {
                return self.open_view(action);
            }
            Action::Rollback if !screen.act => self.act_is_off(keymap),
            Action::Rollback if self.history_cursor => return vec![Event::Rollback],
            Action::Rollback => {
                let key = keymap
                    .keys_for(Action::Detail)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "unbound".to_owned());
                self.message = Some(format!("choose a generation first ({key})"));
            }
            Action::Down => self.history_scroll = self.history_scroll.saturating_add(n),
            Action::Up => self.history_scroll = self.history_scroll.saturating_sub(n),
            Action::HalfPageDown => {
                self.history_scroll = self.history_scroll.saturating_add(step);
            }
            Action::HalfPageUp => self.history_scroll = self.history_scroll.saturating_sub(step),
            Action::Top => self.history_scroll = 0,
            Action::Bottom => self.history_scroll = usize::MAX,
            // To the generations, and from there back to the timeline.
            Action::Detail => {
                self.history_cursor = !self.history_cursor;
                self.history_follow = self.history_cursor;
                self.history_scroll = if self.history_cursor {
                    self.history_jump
                } else {
                    0
                };
            }
            Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Refresh
            | Action::Help
            | Action::Command
            | Action::Log
            | Action::Diff
            | Action::Runners
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Freeze => {}
        }
        Vec::new()
    }

    /// What an action does while the restart preview is open: scroll it, close it, or go on to
    /// the update it was for. Nothing else reaches what it covers.
    fn preview_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        let scroll = &mut self.preview_scroll;
        match action {
            Action::Quit => return vec![Event::PreviewClosed],
            Action::Update => {
                return vec![Event::UpdatePreviewed {
                    machine: self.preview_of.clone(),
                }];
            }
            Action::Down => *scroll = scroll.saturating_add(n),
            Action::Up => *scroll = scroll.saturating_sub(n),
            Action::HalfPageDown => *scroll = scroll.saturating_add(step),
            Action::HalfPageUp => *scroll = scroll.saturating_sub(step),
            Action::Top => *scroll = 0,
            Action::Bottom => *scroll = usize::MAX,
            _ => {}
        }
        Vec::new()
    }

    /// What an action does while the runners tab is open: scroll it, or close it. As for the diff,
    /// nothing else: the tab covers the list, and `q` closes it rather than quitting from under it.
    /// The tab has no action of its own to take: it is read-only.
    fn runners_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        match action {
            Action::Quit | Action::Runners => self.runners_open = false,
            Action::Down => self.runners_scroll = self.runners_scroll.saturating_add(n),
            Action::Up => self.runners_scroll = self.runners_scroll.saturating_sub(n),
            Action::HalfPageDown => {
                self.runners_scroll = self
                    .runners_scroll
                    .saturating_add(n.saturating_mul(half / 2).max(1));
            }
            Action::HalfPageUp => {
                self.runners_scroll = self
                    .runners_scroll
                    .saturating_sub(n.saturating_mul(half / 2).max(1));
            }
            Action::Top => self.runners_scroll = 0,
            Action::Bottom => self.runners_scroll = usize::MAX,
            Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Refresh
            | Action::Help
            | Action::Command
            | Action::Detail
            | Action::Log
            | Action::Diff
            | Action::Journal
            | Action::History
            | Action::Vars
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
            | Action::Freeze
            | Action::Inspect => {}
        }
        Vec::new()
    }

    /// What an action does while the package diff is open: scroll it, or close it. Nothing
    /// else, because the overlay covers the list (a key that moved the selection or started
    /// a refresh would act unseen), and `q`, whatever it is bound to, closes the overlay
    /// rather than quitting auspex from under it.
    fn diff_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        match action {
            Action::Quit | Action::Diff => {
                self.diff_open = false;
                return vec![Event::AccessViewClosed];
            }
            Action::Down => self.diff_scroll = self.diff_scroll.saturating_add(n),
            Action::Up => self.diff_scroll = self.diff_scroll.saturating_sub(n),
            Action::HalfPageDown => {
                self.diff_scroll = self
                    .diff_scroll
                    .saturating_add(n.saturating_mul(half / 2).max(1));
            }
            Action::HalfPageUp => {
                self.diff_scroll = self
                    .diff_scroll
                    .saturating_sub(n.saturating_mul(half / 2).max(1));
            }
            Action::Top => self.diff_scroll = 0,
            Action::Bottom => self.diff_scroll = usize::MAX,
            Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Refresh
            | Action::Help
            | Action::Command
            | Action::Detail
            | Action::Log
            | Action::Runners
            | Action::Journal
            | Action::History
            | Action::Vars
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
            | Action::Freeze
            | Action::Inspect => {}
        }
        Vec::new()
    }

    /// What an action does while the Log tab is open: scroll it, switch it, or close it.
    ///
    /// The tab follows the tail until the operator scrolls up (`k`, `Ctrl-u`, `gg`); `G`, or
    /// scrolling down to the end, follows again. The drawing knows how long the output is and
    /// writes the first visible row back into [`LogTab::scroll`] each frame, so "up" is
    /// always one row up from what is on screen. As with the diff overlay, nothing else acts
    /// unseen behind it, and a plain `q` closes the tab instead of quitting.
    fn log_action(&mut self, action: Action, n: usize, half: usize) -> Vec<Event> {
        let step = n.saturating_mul(half / 2).max(1);
        match action {
            Action::Quit | Action::Log => self.log_open = false,
            // Between the actions' output and the adapters' notes.
            Action::Detail => {
                self.log.notes = !self.log.notes;
                self.log.scroll = 0;
                self.log.unfollowed = false;
            }
            Action::Up => {
                self.log.unfollowed = true;
                self.log.scroll = self.log.scroll.saturating_sub(n);
            }
            Action::HalfPageUp => {
                self.log.unfollowed = true;
                self.log.scroll = self.log.scroll.saturating_sub(step);
            }
            Action::Top => {
                self.log.unfollowed = true;
                self.log.scroll = 0;
            }
            // Following: down has nowhere to go.
            Action::Down if self.log.unfollowed => {
                self.log.scroll = self.log.scroll.saturating_add(n);
            }
            Action::HalfPageDown if self.log.unfollowed => {
                self.log.scroll = self.log.scroll.saturating_add(step);
            }
            Action::Bottom => {
                self.log.unfollowed = false;
                self.log.scroll = usize::MAX;
            }
            Action::Down
            | Action::HalfPageDown
            | Action::Search
            | Action::SearchNext
            | Action::SearchPrevious
            | Action::Refresh
            | Action::Help
            | Action::Command
            | Action::Diff
            | Action::Runners
            | Action::Journal
            | Action::History
            | Action::Vars
            | Action::Act
            | Action::Update
            | Action::UpdateAll
            | Action::Build
            | Action::Shell
            | Action::Reboot
            | Action::Rollback
            | Action::Freeze
            | Action::Inspect => {}
        }
        Vec::new()
    }

    fn prompt_key(&mut self, prompt: Prompt, key: Key, screen: Screen) -> Vec<Event> {
        let cancel = key == Key::plain(KeyCode::Esc)
            || key
                == (Key {
                    code: KeyCode::Char('c'),
                    ctrl: true,
                });
        match prompt {
            Prompt::Search {
                mut input,
                previous,
                origin,
            } => {
                if cancel {
                    return vec![Event::Search(previous)];
                }
                match key.code {
                    // `tag=…` is a filter, not a name: the search and the cursor go back.
                    KeyCode::Enter if input.trim_start().starts_with("tag=") => {
                        let mut events = vec![Event::Search(previous)];
                        events.extend(origin.map(Event::Select));
                        events.push(Event::Filter(words(&input)));
                        events
                    }
                    KeyCode::Enter => Vec::new(),
                    KeyCode::Backspace if input.is_empty() => vec![Event::Search(previous)],
                    KeyCode::Backspace => {
                        input.pop();
                        let query = input.clone();
                        self.prompt = Some(Prompt::Search {
                            input,
                            previous,
                            origin,
                        });
                        vec![Event::Search(query)]
                    }
                    _ => {
                        if let Some(c) = key.text() {
                            input.push(c);
                        }
                        let query = input.clone();
                        self.prompt = Some(Prompt::Search {
                            input,
                            previous,
                            origin,
                        });
                        vec![Event::Search(query)]
                    }
                }
            }
            Prompt::Command { mut input } => {
                if cancel {
                    return Vec::new();
                }
                match key.code {
                    KeyCode::Enter => self.command(input.trim(), screen),
                    KeyCode::Backspace if input.is_empty() => Vec::new(),
                    KeyCode::Backspace => {
                        input.pop();
                        self.prompt = Some(Prompt::Command { input });
                        Vec::new()
                    }
                    _ => {
                        if let Some(c) = key.text() {
                            input.push(c);
                        }
                        self.prompt = Some(Prompt::Command { input });
                        Vec::new()
                    }
                }
            }
        }
    }

    /// `:q`, `:refresh`, `:filter`, `:group`, `:journal`, `:inputs` and `:update`; the plan's other
    /// commands are later
    /// steps.
    fn command(&mut self, command: &str, screen: Screen) -> Vec<Event> {
        let mut parts = command.split_whitespace();
        if parts.next() == Some("journal") {
            return self.journal_command(&parts.collect::<Vec<_>>());
        }
        match command {
            "" => Vec::new(),
            "q" | "quit" => vec![Event::Quit],
            "refresh" => self.refresh(screen),
            "inputs" => self.open_inputs(),
            other => {
                let mut words = words(other).into_iter();
                match words.next().as_deref() {
                    Some("filter") => vec![Event::Filter(words.collect())],
                    Some("group") => vec![Event::Group(words.collect())],
                    Some("update") => vec![Event::UpdateCommand(words.collect())],
                    _ => {
                        self.message = Some(format!(
                            "unknown :{} (:q :refresh :filter :group :journal :inputs :update)",
                            sanitize_line(other)
                        ));
                        Vec::new()
                    }
                }
            }
        }
    }
}

impl Input {
    /// `:journal <unit> [<time>]`. The words are checked here, so that nothing that may not
    /// reach a shell ever becomes an event.
    fn journal_command(&mut self, words: &[&str]) -> Vec<Event> {
        let parsed = match words {
            [unit] => unit_of_word(unit).map(|u| (u, Since::DEFAULT)),
            [unit, since] => unit_of_word(unit).and_then(|u| Ok((u, Since::parse(since)?))),
            _ => Err("usage: :journal <unit> [2h]".to_owned()),
        };
        match parsed {
            Ok((unit, since)) => vec![Event::UnitJournal { unit, since }],
            Err(why) => {
                self.message = Some(why);
                Vec::new()
            }
        }
    }

    /// A refresh, unless the last one started under [`MIN_RESTART`] ago and is still reading
    /// its machine list: holding `r` would otherwise start and kill one `nix` per key
    /// repeat (review finding 6). Later it goes through, and the core's `Refresh` cancels a
    /// hung list request and asks again (re-review).
    fn refresh(&mut self, screen: Screen) -> Vec<Event> {
        if screen.listing_for.is_some_and(|d| d < MIN_RESTART) {
            self.message =
                Some("a refresh is starting; press again in a moment to restart it".to_owned());
            return Vec::new();
        }
        vec![Event::Refresh]
    }
}

/// How many `n` steps to send for a count of `n` over `matches` matches.
///
/// The matches form a cycle: the first step lands on a match and every further step moves
/// round the cycle, so `n` and `((n - 1) % matches) + 1` land on the same row, and a count
/// of 99 999 costs at most one lap. With no match a step does nothing, so one is enough.
#[must_use]
pub const fn steps(n: usize, matches: usize) -> usize {
    if matches == 0 || n == 0 {
        return 1;
    }
    (n - 1) % matches + 1
}

/// Rows for `n` half pages of `screen`'s page: the core's half page is `max(page / 2, 1)`.
const fn half_pages(n: usize, screen: Screen) -> usize {
    let half = if screen.page / 2 > 1 {
        screen.page / 2
    } else {
        1
    };
    let n = if n < screen.rows { n } else { screen.rows };
    let n = if n > 1 { n } else { 1 };
    n.saturating_mul(half)
}
