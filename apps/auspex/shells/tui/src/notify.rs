//! Telling the operator (AUS-14): ntfy and the desktop.
//!
//! The core says what happened ([`auspex_core::effects::NotifyRequest`]) and the domain which
//! channel wants it; here are the channels, the terminal's focus and the clock. Nothing waits
//! for a send: it is a task of its own, a failure is one log line, and leaving waits at most
//! [`DRAIN`] plus [`KILL`] for what is still in flight.
//!
//! A shell sends nothing until it is told where ([`crate::shell::Shell::set_notifier`]): the
//! TUI does, headless runs (`--plain`, `--json`) never do, and the demo only logs.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use auspex_core::RequestId;
use auspex_core::effects::NotifyRequest;
use auspex_domain::notify::TITLE;
use auspex_effects::http::HttpClient;
use auspex_effects::{CancellationToken, desktop, ntfy};
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use crate::config::Settings;
use crate::log::Log;

/// How long leaving waits for notifications in flight.
pub const DRAIN: Duration = Duration::from_secs(2);

/// How long it then waits for the cancelled ones to kill what they started.
pub const KILL: Duration = Duration::from_millis(500);

/// Where notifications go.
#[derive(Debug, Default)]
pub enum Sink {
    /// Nowhere.
    #[default]
    Off,
    /// The demo: the Log tab says what would have been sent.
    Demo,
    /// The real channels.
    Real(Box<Channels>),
}

/// The real channels, each `None` when it is off.
#[derive(Debug)]
pub struct Channels {
    ntfy: Option<Ntfy>,
    /// The `notify-send` to run.
    desktop: Option<OsString>,
}

#[derive(Debug, Clone)]
struct Ntfy {
    client: Result<HttpClient, String>,
    target: ntfy::Target,
    token_file: Option<PathBuf>,
}

impl Sink {
    /// The channels `settings` asks for, with `notify_send` as the desktop's program.
    #[must_use]
    pub fn real(settings: &Settings, notify_send: OsString) -> Self {
        Self::Real(Box::new(Channels {
            ntfy: settings.ntfy.as_ref().map(|n| Ntfy {
                client: HttpClient::new(),
                target: n.target.clone(),
                token_file: n.token_file.clone(),
            }),
            desktop: settings.notify.desktop.then_some(notify_send),
        }))
    }
}

/// The shell's notification state.
#[derive(Debug, Default)]
pub struct Notifier {
    sink: Mutex<Arc<Sink>>,
    /// Whether the terminal has the focus; `None` until it has said.
    focus: Mutex<Option<bool>>,
    /// When what a notification may be about started.
    started: Mutex<HashMap<RequestId, Instant>>,
    tasks: TaskTracker,
    cancel: CancellationToken,
    /// That the desktop does not work is said once, until it works again.
    desktop_said: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Notifier {
    /// Sends from now on go to `sink`.
    pub fn set(&self, sink: Sink) {
        *lock(&self.sink) = Arc::new(sink);
    }

    /// What the terminal last said about its focus.
    pub fn set_focus(&self, focused: Option<bool>) {
        *lock(&self.focus) = focused;
    }

    /// Starts the clock for `id`.
    pub fn started(&self, id: RequestId) {
        lock(&self.started).insert(id, Instant::now());
    }

    /// Stops the clock for `id`: it ended in a way nobody is told about.
    pub fn forget(&self, id: RequestId) {
        lock(&self.started).remove(&id);
    }

    /// How many clocks are running.
    #[must_use]
    pub fn clocks(&self) -> usize {
        lock(&self.started).len()
    }

    /// Sends `request` wherever it belongs, without waiting.
    pub fn tell(&self, request: &NotifyRequest, log: &Arc<Log>) {
        let took = request
            .since
            .and_then(|id| lock(&self.started).remove(&id))
            .map(|from| from.elapsed());
        let message = &request.message;
        let focus = *lock(&self.focus);
        let body = message.body(took);
        let sink = Arc::clone(&lock(&self.sink));
        match &*sink {
            Sink::Off => {}
            Sink::Demo => {
                let to = match (message.goes_to_ntfy(), message.goes_to_desktop(focus)) {
                    (true, true) => "ntfy and desktop",
                    (true, false) => "ntfy",
                    (false, true) => "desktop",
                    (false, false) => return,
                };
                log.line(&format!("demo, not sent ({to}): {body}"));
            }
            Sink::Real(channels) => {
                if let Some(ntfy) = channels.ntfy.clone().filter(|_| message.goes_to_ntfy()) {
                    self.publish(ntfy, body.clone(), Arc::clone(log));
                }
                if let Some(program) = channels
                    .desktop
                    .clone()
                    .filter(|_| message.goes_to_desktop(focus))
                {
                    self.show(program, body, Arc::clone(log));
                }
            }
        }
    }

    fn publish(&self, to: Ntfy, body: String, log: Arc<Log>) {
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            let client = match &to.client {
                Ok(client) => client,
                Err(why) => return log.line(&format!("notification not sent: ntfy: {why}")),
            };
            let token_file = to.token_file.as_deref();
            let sent = ntfy::publish(
                client,
                &to.target,
                token_file,
                TITLE,
                &body,
                ntfy::TIMEOUT,
                &cancel,
            )
            .await;
            match sent {
                Ok(Ok(())) => {}
                Ok(Err(why)) => log.line(&format!("notification not sent: {why}")),
                Err(_) => log.line("notification not sent: ntfy: auspex is leaving"),
            }
        });
    }

    fn show(&self, program: OsString, body: String, log: Arc<Log>) {
        let said = Arc::clone(&self.desktop_said);
        if cfg!(target_os = "macos") {
            if !said.swap(true, Ordering::SeqCst) {
                log.line("desktop notifications are not supported on macOS");
            }
            return;
        }
        let cancel = self.cancel.clone();
        self.tasks.spawn(async move {
            let shown = desktop::notify(&program, TITLE, &body, desktop::TIMEOUT, &cancel).await;
            match shown {
                Ok(Ok(())) => said.store(false, Ordering::SeqCst),
                Err(_) => {}
                Ok(Err(desktop::Failure::Missing)) => {
                    let name = program.to_string_lossy();
                    if !said.swap(true, Ordering::SeqCst) {
                        log.line(&format!(
                            "no desktop notifications: {name} is not installed"
                        ));
                    }
                }
                Ok(Err(desktop::Failure::Failed(why))) => {
                    if !said.swap(true, Ordering::SeqCst) {
                        log.line(&format!("notification not sent: {why}"));
                    }
                }
            }
        });
    }

    /// Waits for what is in flight, a bounded time, then cancels it.
    pub async fn drain(&self) {
        self.tasks.close();
        if tokio::time::timeout(DRAIN, self.tasks.wait())
            .await
            .is_err()
        {
            self.cancel.cancel();
            let _ = tokio::time::timeout(KILL, self.tasks.wait()).await;
        }
    }
}
