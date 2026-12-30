//! ntfy, `notify-send` and `[ntfy]`/`[notify]` (AUS-14), against a local listener and a fake
//! program. Nothing here can reach a real ntfy server or the real desktop: the URL is a port
//! of this process, and the program is a path in a temporary directory.

mod common;

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use auspex_core::effects::NotifyRequest;
use auspex_core::view::ConfirmKind;
use auspex_core::{Event, RequestId};
use auspex_domain::notify::{Action, Message, Outcome};
use auspex_tui::config::{self, Settings};
use auspex_tui::log::Log;
use auspex_tui::notify::{DRAIN, KILL, Notifier, Sink};
use auspex_tui::shell::Shell;

const TOKEN: &str = "tk_verysecrettoken0123456789";

/// A server that answers every request with `status` (`None`: never answers) and hands over
/// what it was sent.
fn server(status: Option<u16>) -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let held = Mutex::new(Vec::new());
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut got = Vec::new();
            let mut buf = [0; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got);
                let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    body.len() >= length
                });
                if whole || n == 0 {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
            match status {
                Some(status) => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nLocation: /elsewhere\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{TOKEN}",
                        TOKEN.len()
                    );
                }
                None => held.lock().unwrap().push(stream),
            }
        }
    });
    (url, rx)
}

fn settings(toml: &str) -> Settings {
    let (settings, warnings) = config::parse(toml).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    settings
}

fn ntfy(url: &str, more: &str) -> String {
    format!("[ntfy]\nurl = \"{url}\"\ntopic = \"fleet-test\"\n{more}")
}

/// A fake `notify-send` that appends each argument, and a `--` line between calls, to `calls`.
fn fake_desktop(dir: &Path, body: &str) -> Option<std::path::PathBuf> {
    let t = common::tools(&[])?;
    Some(t.script(dir, "notify-send", body))
}

const RECORD: &str = "for a in \"$@\"; do printf '%s\\n' \"$a\" >> '@dir@/calls'; done\n\
                      printf 'END\\n' >> '@dir@/calls'";

fn ended(action: Action, machine: &str) -> NotifyRequest {
    NotifyRequest {
        message: Message::Ended {
            action,
            machine: machine.to_owned(),
            outcome: Outcome::Failed,
        },
        since: None,
    }
}

fn unreachable() -> NotifyRequest {
    NotifyRequest {
        message: Message::Unreachable {
            machines: vec!["terra".to_owned()],
        },
        since: None,
    }
}

fn notifier(toml: &str, program: &Path) -> (Notifier, Arc<Log>) {
    let notifier = Notifier::default();
    notifier.set(Sink::real(&settings(toml), program.into()));
    (notifier, Arc::new(Log::memory()))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

// --- config ------------------------------------------------------------------------------

#[test]
fn ntfy_needs_both_url_and_topic_and_quotes_neither() {
    assert_eq!(settings("").ntfy, None);
    assert!(settings("").notify.desktop, "on by default");
    assert!(!settings("[notify]\ndesktop = false").notify.desktop);
    for (toml, key) in [
        ("[ntfy]\nurl = \"https://n.example\"", "ntfy.topic"),
        ("[ntfy]\ntopic = \"hunter2\"", "ntfy.url"),
        (
            "[ntfy]\nurl = \"ftp://n.example\"\ntopic = \"t\"",
            "ntfy.url",
        ),
        (
            "[ntfy]\nurl = \"https://u:hunter2@n.example\"\ntopic = \"t\"",
            "ntfy.url",
        ),
        (
            "[ntfy]\nurl = \"https://n.example\"\ntopic = \"hunter2/../x\"",
            "ntfy.topic",
        ),
        (
            "[ntfy]\nurl = \"https://n.example/hunter2\"\ntopic = \"t\"",
            "nothing after the host",
        ),
        (
            "[ntfy]\nurl = \"https://n.example\"\ntopic = \"\"",
            "ntfy.topic",
        ),
        (
            "[ntfy]\nurl = \"http://n.example\"\ntopic = \"t\"\ntoken_file = \"/t\"",
            "ntfy.url",
        ),
    ] {
        let error = config::parse(toml).unwrap_err();
        assert!(error.contains(key), "{toml}: {error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
    let topic = |n| {
        format!(
            "[ntfy]\nurl = \"https://n.example\"\ntopic = \"{}\"",
            "a".repeat(n)
        )
    };
    assert!(config::parse(&topic(64)).is_ok(), "64 is the longest");
    assert!(config::parse(&topic(65)).is_err());
}

#[test]
fn settings_never_print_the_topic_or_the_url() {
    let s = settings(&ntfy("https://ntfy.private.example", ""));
    let shown = format!("{s:?}");
    assert!(
        !shown.contains("fleet-test") && !shown.contains("ntfy.private"),
        "{shown}"
    );
}

// --- ntfy --------------------------------------------------------------------------------

#[tokio::test]
async fn one_post_to_the_root_with_everything_in_the_body() {
    let (url, got) = server(Some(200));
    let (n, log) = notifier(&ntfy(&url, "[notify]\ndesktop = false"), Path::new("/x"));
    let hostile = "a\"}\r\nX-Evil: 1\u{1b}[31m<b>";
    n.tell(&ended(Action::Update, hostile), &log);
    n.drain().await;
    let request = got.recv_timeout(Duration::from_secs(5)).unwrap();
    let (head, body) = request.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST / HTTP/1.1"), "{head}");
    assert!(
        !head.contains("Evil") && !head.contains("fleet-test"),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("authorization"), "{head}");
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["topic"], "fleet-test");
    assert_eq!(body["title"], "auspex");
    assert_eq!(body["message"], "update of a\"}X-Evil: 1<b> failed");
    assert!(log.lines().is_empty(), "{:?}", log.lines());
    assert!(got.try_recv().is_err(), "one request");
}

#[tokio::test]
async fn a_build_and_a_missing_section_make_no_request() {
    let (url, got) = server(Some(200));
    let (n, log) = notifier(&ntfy(&url, "[notify]\ndesktop = false"), Path::new("/x"));
    n.tell(&ended(Action::Build, "terra"), &log);
    let (off, _) = notifier("[notify]\ndesktop = false", Path::new("/x"));
    off.tell(&ended(Action::Update, "terra"), &log);
    n.drain().await;
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
}

#[tokio::test]
async fn a_refusal_is_one_log_line_without_secrets_or_a_second_request() {
    let dir = common::tempdir();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let more = format!(
        "token_file = \"{}\"\n[notify]\ndesktop = false",
        token_file.display()
    );
    for status in [403, 500, 302] {
        let (url, got) = server(Some(status));
        let toml = ntfy(&url, &more);
        assert!(!format!("{:?}", settings(&toml)).contains(TOKEN));
        let (n, log) = notifier(&toml, Path::new("/x"));
        n.tell(&ended(Action::Update, "terra"), &log);
        n.drain().await;
        let request = got.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(request.contains(&format!("Bearer {TOKEN}")), "{request}");
        assert_eq!(
            log.lines(),
            [format!(
                "notification not sent: ntfy answered HTTP {status}"
            )]
        );
        assert!(
            got.recv_timeout(Duration::from_millis(300)).is_err(),
            "no retry"
        );
    }
}

#[tokio::test]
async fn a_token_file_others_can_read_sends_nothing() {
    let dir = common::tempdir();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, TOKEN).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (url, got) = server(Some(200));
    let more = format!(
        "token_file = \"{}\"\n[notify]\ndesktop = false",
        token_file.display()
    );
    let (n, log) = notifier(&ntfy(&url, &more), Path::new("/x"));
    n.tell(&ended(Action::Update, "terra"), &log);
    n.drain().await;
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("chmod 600"), "{lines:?}");
    assert!(!lines[0].contains(TOKEN), "{lines:?}");
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
}

#[tokio::test]
async fn a_server_that_hangs_holds_leaving_for_the_bound_and_no_longer() {
    let (url, got) = server(None);
    let (n, log) = notifier(&ntfy(&url, "[notify]\ndesktop = false"), Path::new("/x"));
    let start = Instant::now();
    n.tell(&ended(Action::Update, "terra"), &log);
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "telling never waits"
    );
    n.drain().await;
    common::assert_within(
        start.elapsed(),
        DRAIN + KILL + Duration::from_secs(1),
        "drain",
    );
    assert!(start.elapsed() >= DRAIN);
    assert!(got.try_recv().is_ok());
    assert_eq!(
        log.lines(),
        ["notification not sent: ntfy: auspex is leaving"]
    );
}

// --- the desktop -------------------------------------------------------------------------

#[tokio::test]
async fn notify_send_gets_an_argv_with_the_text_after_two_dashes_and_escaped() {
    let dir = common::tempdir();
    let Some(program) = fake_desktop(dir.path(), RECORD) else {
        return;
    };
    let (n, log) = notifier("", &program);
    n.set_focus(Some(false));
    let hostile = "-u <b>&$(touch x)\\074";
    n.tell(&ended(Action::Update, hostile), &log);
    n.drain().await;
    assert_eq!(
        read(&dir.path().join("calls")),
        "--app-name=auspex\n--\nauspex\nupdate of -u &lt;b&gt;&amp;$(touch x)\\\\074 failed\nEND\n"
    );
    assert!(log.lines().is_empty(), "{:?}", log.lines());
}

#[tokio::test]
async fn the_desktop_follows_the_focus() {
    let dir = common::tempdir();
    let Some(program) = fake_desktop(dir.path(), RECORD) else {
        return;
    };
    for (focus, request, shown) in [
        (None, ended(Action::Update, "terra"), true),
        (None, unreachable(), false),
        (Some(true), ended(Action::Update, "terra"), false),
        (Some(true), unreachable(), false),
        (Some(false), unreachable(), true),
        (Some(false), ended(Action::Build, "terra"), true),
    ] {
        let calls = dir.path().join("calls");
        let _ = std::fs::remove_file(&calls);
        let (n, log) = notifier("", &program);
        n.set_focus(focus);
        n.tell(&request, &log);
        n.drain().await;
        assert_eq!(!read(&calls).is_empty(), shown, "{focus:?} {request:?}");
    }
    std::fs::remove_file(dir.path().join("calls")).unwrap();
    let (n, log) = notifier("[notify]\ndesktop = false", &program);
    n.set_focus(Some(false));
    n.tell(&unreachable(), &log);
    n.drain().await;
    assert_eq!(read(&dir.path().join("calls")), "", "off");
}

#[tokio::test]
async fn a_missing_notify_send_is_said_once() {
    let dir = common::tempdir();
    let program = dir.path().join("nothing");
    let (n, log) = notifier("", &program);
    for _ in 0..3 {
        n.tell(&ended(Action::Update, "terra"), &log);
        // Waits for the send; the next one is still taken.
        n.drain().await;
    }
    assert_eq!(
        log.lines(),
        [format!(
            "no desktop notifications: {} is not installed",
            program.display()
        )]
    );
}

#[tokio::test]
async fn a_failing_and_a_hanging_notify_send_are_one_line_each() {
    for (body, why) in [("exit 3", "exit status: 3"), ("sleep 30", "did not finish")] {
        let dir = common::tempdir();
        let Some(t) = common::tools(&["sleep"]) else {
            return;
        };
        let body = body.replace("sleep", "@sleep@");
        let program = t.script(dir.path(), "notify-send", &body);
        let (n, log) = notifier("", &program);
        n.tell(&ended(Action::Update, "terra"), &log);
        // Past the program's own deadline, before leaving cuts it off.
        tokio::time::sleep(auspex_effects::desktop::TIMEOUT + Duration::from_secs(1)).await;
        n.drain().await;
        let lines = log.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(why), "{lines:?}");
    }
}

/// Waits for `ready`, at most [`common::PATIENT`].
async fn until(shell: &Shell, ready: impl Fn() -> bool) {
    let wait = async {
        while !ready() {
            shell.changed().await;
        }
    };
    tokio::time::timeout(common::PATIENT, wait)
        .await
        .expect("it never happened");
}

fn asked_to_update_all(shell: &Shell) -> bool {
    shell
        .view()
        .confirm
        .is_some_and(|c| c.kind == ConfirmKind::UpdateAll)
}

// --- the shell and the demo --------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn the_demo_says_in_the_log_what_it_would_have_sent() {
    let shell = common::settled_demo().await;
    shell.set_notifier(Sink::Demo);
    shell.send(Event::BuildSelected);
    until(&shell, || {
        shell
            .log
            .lines()
            .iter()
            .any(|l| l.starts_with("demo, not sent"))
    })
    .await;
    let lines = shell.log.lines();
    let line = lines
        .iter()
        .find(|l| l.starts_with("demo, not sent"))
        .unwrap();
    assert!(
        line.starts_with("demo, not sent (desktop): build of "),
        "{line}"
    );
    assert!(line.contains(" after "), "timed: {line}");
}

#[test]
fn an_unset_clock_is_left_out() {
    let notifier = Notifier::default();
    notifier.set(Sink::Demo);
    let log = Arc::new(Log::memory());
    let mut request = ended(Action::Update, "terra");
    request.since = Some(RequestId(7));
    notifier.tell(&request, &log);
    assert_eq!(
        log.lines(),
        ["demo, not sent (ntfy and desktop): update of terra failed"]
    );
}

#[tokio::test]
async fn a_failing_notify_send_is_said_once_until_it_works_again() {
    let dir = common::tempdir();
    let Some(t) = common::tools(&[]) else {
        return;
    };
    let program = t.script(
        dir.path(),
        "notify-send",
        "if [ -e '@dir@/broken' ]; then exit 3; fi",
    );
    let (n, log) = notifier("", &program);
    let broken = dir.path().join("broken");
    for works in [false, false, true, false, false] {
        if works {
            std::fs::remove_file(&broken).unwrap();
        } else {
            std::fs::write(&broken, "").unwrap();
        }
        n.tell(&ended(Action::Update, "terra"), &log);
        n.drain().await;
    }
    assert_eq!(log.lines().len(), 2, "{:?}", log.lines());
}

#[tokio::test]
async fn quitting_delivers_what_an_action_that_just_ended_had_to_say() {
    let dir = common::tempdir();
    let Some(t) = common::tools(&["sleep"]) else {
        return;
    };
    let program = t.script(
        dir.path(),
        "notify-send",
        "echo > '@dir@/begun'\n@sleep@ 1\necho > '@dir@/done'",
    );
    let shell = common::settled_demo().await;
    shell.set_notifier(Sink::real(&settings(""), program.into()));
    shell.send(Event::BuildSelected);
    let start = Instant::now();
    while !dir.path().join("begun").exists() {
        assert!(start.elapsed() < common::PATIENT, "the build never ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shell.shutdown().await;
    assert!(dir.path().join("done").exists(), "leaving did not wait");
}

#[tokio::test(start_paused = true)]
async fn an_update_of_all_says_how_long_it_took() {
    let shell = common::settled_demo().await;
    shell.set_notifier(Sink::Demo);
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell.send(Event::UpdateAll);
    until(&shell, || asked_to_update_all(&shell)).await;
    shell.send(Event::ConfirmAnswer(true));
    let told = |l: &String| l.starts_with("demo, not sent") && l.contains("update of all");
    until(&shell, || shell.log.lines().iter().any(told)).await;
    let lines = shell.log.lines();
    let line = lines.iter().find(|l| told(l)).unwrap();
    assert!(line.contains(" after "), "{line}");
}

#[tokio::test(start_paused = true)]
async fn an_update_of_all_that_is_stopped_leaves_no_clock_behind() {
    let shell = common::settled_demo().await;
    shell.set_notifier(Sink::Demo);
    shell.send(Event::ToggleAct);
    shell.send(Event::ConfirmAnswer(true));
    shell.send(Event::UpdateAll);
    until(&shell, || asked_to_update_all(&shell)).await;
    shell.send(Event::ConfirmAnswer(true));
    until(&shell, || shell.clocks() > 0).await;
    shell.send(Event::Quit);
    shell.send(Event::ConfirmAnswer(true));
    until(&shell, || shell.view().quit).await;
    until(&shell, || shell.clocks() == 0).await;
    let lines = shell.log.lines();
    assert!(
        !lines.iter().any(|l| l.contains("update of all")),
        "stopped: {lines:?}"
    );
}

#[tokio::test]
async fn a_failing_notify_send_says_why_without_the_title_or_the_text() {
    let dir = common::tempdir();
    let Some(t) = common::tools(&[]) else {
        return;
    };
    // As a program that quotes its arguments back would, with a colour in it.
    let program = t.script(
        dir.path(),
        "notify-send",
        "echo first >&2\nprintf '\\033[31mbad arguments: %s\\n' \"$*\" >&2\nexit 1",
    );
    let (n, log) = notifier("", &program);
    n.tell(&ended(Action::Update, "terra"), &log);
    n.drain().await;
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    // It is named as configured; what it said follows.
    let named = format!("notification not sent: {}: ", program.display());
    let line = lines[0].strip_prefix(&named).expect(&lines[0]);
    assert!(line.starts_with("exit status: 1: bad arguments:"), "{line}");
    for kept_out in ["terra", "update of", "auspex", "first", "\u{1b}"] {
        assert!(!line.contains(kept_out), "{kept_out:?} in {line}");
    }
}
