//! `:journal` through the core: who is asked, who is left out, and what closes, stops and
//! reorders it. Requests are resolved by hand.

mod support;

use auspex_core::{Event, HostState, UnitJournalRequest, UnitJournalView};
use auspex_domain::journals::{Entry, Found, Since, unit_of_word};
use auspex_domain::observe::ProbeOutcome;
use crux_core::Request;
use support::*;

const FLEET: &str = r#"{
  "terra": {"deploy": {"targetHost": "root@192.168.1.10"}},
  "luna":  {"deploy": {"targetHost": "root@192.168.1.11"}},
  "new":   {"deploy": {"targetHost": "root@192.168.1.13"}},
  "mac":   {"deploy": {"targetHost": "admin@192.168.1.12"}, "machineClass": "darwin"},
  "broken": {"deploy": {"targetHost": "-oProxyCommand=sh"}}
}"#;

fn ask() -> Event {
    Event::UnitJournal {
        unit: unit_of_word("caddy").unwrap(),
        since: Since::DEFAULT,
    }
}

fn started() -> Shell {
    let mut shell = Shell::new();
    shell.start_with(bare_config(), FLEET);
    // No system installed; `terra` unprobed, `luna` unreachable: both still asked.
    shell.probe("new", observed("", ""));
    shell.probe("luna", unreachable("no route"));
    shell
}

fn view(shell: &Shell) -> UnitJournalView {
    shell.view().unit_journal.expect("the view is open")
}

fn state(shell: &Shell, machine: &str) -> HostState {
    let hosts = view(shell).hosts;
    hosts
        .into_iter()
        .find(|h| h.machine == machine)
        .unwrap()
        .state
}

fn take(shell: &mut Shell, machine: &str) -> Request<UnitJournalRequest> {
    let at = shell
        .unit_journals
        .iter()
        .position(|r| r.operation.machine == machine)
        .unwrap();
    shell.unit_journals.remove(at)
}

fn lines(time: &str, text: &str) -> Found {
    Found::Entries {
        entries: vec![Entry {
            time: time.to_owned(),
            lines: vec![text.to_owned()],
        }],
        cut: false,
        partial: false,
        unread: 0,
    }
}

fn texts(shell: &Shell) -> Vec<String> {
    view(shell)
        .lines
        .iter()
        .filter_map(|l| l.text.clone())
        .collect()
}

#[test]
fn nothing_runs_by_itself_and_the_command_asks_the_nixos_machines() {
    let mut shell = started();
    assert!(shell.unit_journals.is_empty());
    shell.send(ask());
    let mut asked: Vec<&str> = shell
        .unit_journals
        .iter()
        .map(|r| r.operation.machine.as_str())
        .collect();
    asked.sort_unstable();
    assert_eq!(asked, ["luna", "terra"]);
    assert_eq!(state(&shell, "mac"), HostState::Mac);
    assert_eq!(state(&shell, "new"), HostState::NotInstalled);
    assert!(matches!(state(&shell, "broken"), HostState::Failed(_)));
    assert_eq!(state(&shell, "terra"), HostState::Waiting);
}

#[test]
fn answers_merge_by_time_and_each_state_is_kept() {
    let mut shell = started();
    shell.send(ask());
    let mut terra = take(&mut shell, "terra");
    let mut luna = take(&mut shell, "luna");
    shell.resolve(&mut terra, Ok(lines("2", "second")));
    assert_eq!(state(&shell, "luna"), HostState::Waiting);
    shell.resolve(&mut luna, Ok(lines("1", "first")));
    assert_eq!(texts(&shell), ["first", "second"]);
    assert_eq!(
        state(&shell, "luna"),
        HostState::Lines {
            partial: false,
            unread: 0
        }
    );

    for (answer, expected) in [
        (Ok(Found::Quiet), HostState::Quiet),
        (Ok(Found::Lacks), HostState::Lacks),
        (Ok(Found::Denied), HostState::Denied),
        (
            Err("one\nssh: \u{1b}[31mno".to_owned()),
            HostState::Failed("ssh: no".to_owned()),
        ),
    ] {
        shell.send(Event::UnitJournalAgain);
        assert_eq!(texts(&shell), Vec::<String>::new());
        let mut terra = take(&mut shell, "terra");
        shell.resolve(&mut terra, answer);
        assert_eq!(state(&shell, "terra"), expected);
        shell.unit_journals.clear();
    }
}

#[test]
fn stop_and_close_cancel_what_is_still_out() {
    let mut shell = started();
    shell.send(ask());
    let mut terra = take(&mut shell, "terra");
    let mut luna = take(&mut shell, "luna");
    shell.resolve(&mut terra, Ok(lines("2", "kept")));
    shell.send(Event::UnitJournalStop);
    assert_eq!(shell.cancels, [luna.operation.id]);
    assert_eq!(state(&shell, "luna"), HostState::NotWaited);
    assert_eq!(texts(&shell), ["kept"]);
    // A late answer changes nothing.
    shell.resolve(&mut luna, Ok(lines("1", "late")));
    assert_eq!(texts(&shell), ["kept"]);

    shell.send(Event::UnitJournalAgain);
    let ids: Vec<_> = shell.unit_journals.iter().map(|r| r.operation.id).collect();
    shell.cancels.clear();
    shell.send(Event::UnitJournalClose);
    assert_eq!(shell.cancels, ids);
    assert_eq!(shell.view().unit_journal, None);
}

#[test]
fn a_refresh_a_quit_and_another_view_end_it() {
    for event in [Event::Refresh, Event::Quit, Event::Journal] {
        let mut shell = started();
        shell.send(Event::Search("terra".to_owned()));
        shell.send(ask());
        let ids: Vec<_> = shell.unit_journals.iter().map(|r| r.operation.id).collect();
        shell.cancels.clear();
        let name = format!("{event:?}");
        shell.send(event);
        assert!(ids.iter().all(|id| shell.cancels.contains(id)), "{name}");
        assert_eq!(shell.view().unit_journal, None, "{name}");
    }
}

#[test]
fn moving_the_selection_leaves_it_open() {
    let mut shell = started();
    shell.send(ask());
    shell.send(Event::Search("terra".to_owned()));
    assert!(shell.view().unit_journal.is_some());
}

#[test]
fn an_unreadable_probe_does_not_leave_a_machine_out() {
    let mut shell = started();
    shell.probe(
        "terra",
        ProbeOutcome::Failed {
            reason: "cut short".to_owned(),
        },
    );
    shell.send(ask());
    assert_eq!(state(&shell, "terra"), HostState::Waiting);
}

/// `r`, or the command again, while machines are still waited for: the old ssh must go, or
/// they keep the six places.
#[test]
fn asking_again_cancels_the_run_before_it() {
    for again in [Event::UnitJournalAgain, ask()] {
        let mut shell = started();
        shell.send(ask());
        let ids: Vec<_> = shell.unit_journals.iter().map(|r| r.operation.id).collect();
        shell.cancels.clear();
        shell.send(again);
        assert_eq!(shell.cancels, ids);
    }
}

#[test]
fn asking_again_keeps_the_unit_and_the_window() {
    let mut shell = started();
    let since = Since::parse("2h").unwrap();
    shell.send(Event::UnitJournal {
        unit: unit_of_word("a.timer").unwrap(),
        since,
    });
    shell.unit_journals.clear();
    shell.send(Event::UnitJournalAgain);
    let op = &shell.unit_journals[0].operation;
    assert_eq!((op.unit.as_str(), op.since), ("a.timer", since));
    assert_eq!(view(&shell).since, since);
}

/// The list's filter is what is shown, not what there is.
#[test]
fn a_filter_on_the_list_changes_nothing_here() {
    let mut shell = started();
    shell.send(Event::Filter(vec!["tag=nothing-has-this".to_owned()]));
    shell.send(ask());
    assert_eq!(shell.unit_journals.len(), 2);
    assert_eq!(view(&shell).hosts.len(), 5);
}
