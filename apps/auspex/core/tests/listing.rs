//! `:filter` and `:group` through the core: what is shown, where the cursor goes, and that no
//! event reaches a hidden machine. No I/O.

mod support;

use auspex_core::effects::EvalAnswer;
use auspex_core::{Config, ConfirmKind, Event, InspectEvent};
use auspex_domain::listing::ListRow;
use support::*;

const FLEET: &str = r#"{
  "alfa":  {"deploy": {"targetHost": "root@192.168.1.10"}, "tags": ["all", "base"]},
  "bravo": {"deploy": {"targetHost": "root@192.168.1.11"}, "tags": ["all", "k8s", "k8s-server"]},
  "delta": {"deploy": {"targetHost": "root@192.168.1.12"}, "tags": ["all", "k8s", "k8s-master"]},
  "echo":  {"deploy": {"targetHost": "root@192.168.1.13"}, "tags": ["base"]},
  "golf":  {"deploy": {"targetHost": "root@192.168.1.14"}, "tags": ["all", "k8s", "k8s-server"]}
}"#;
const ALL: [&str; 5] = ["alfa", "bravo", "delta", "echo", "golf"];

fn config() -> Config {
    Config {
        flake: "/fleet".to_owned(),
        allow_act: true,
        local_system: "x86_64-linux".to_owned(),
        ..Config::default()
    }
}

/// Scanned: every machine has an update pending, `alfa` has a failed unit, `echo` does not
/// answer. Act mode is on.
fn settled() -> Shell {
    let mut s = Shell::new();
    s.start_with(config(), FLEET);
    answer_scan(&mut s);
    s.send(Event::ToggleAct);
    s.send(Event::ConfirmAnswer(true));
    s
}

fn answer_scan(s: &mut Shell) {
    let mut eval = s.take_eval();
    for m in ALL {
        s.eval_item(&mut eval, m, evaluated(m, &path('b', m)));
    }
    s.resolve(&mut eval, EvalAnswer::Finished { error: None });
    for m in ALL {
        let outcome = match m {
            "alfa" => observed(&path('a', m), "failed_units=[{\"unit\":\"a.service\"}]\n"),
            "echo" => unreachable("no route"),
            _ => observed(&path('a', m), ""),
        };
        s.probe(m, outcome);
    }
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

fn filter(s: &mut Shell, text: &str) {
    s.send(Event::Filter(words(text)));
}

fn group(s: &mut Shell, text: &str) {
    s.send(Event::Group(words(text)));
}

fn cursor(s: &Shell) -> Option<String> {
    let v = s.view();
    v.selected.map(|i| v.report.machines[i].name.clone())
}

/// The list as text: headings in brackets.
fn listed(s: &Shell) -> Vec<String> {
    let v = s.view();
    v.list
        .rows
        .iter()
        .map(|r| match r {
            ListRow::Heading(h) => format!("[{h}]"),
            ListRow::Machine(i) => v.report.machines[*i].name.clone(),
        })
        .collect()
}

fn put(s: &mut Shell, machine: &str) {
    s.send(Event::Select(machine.to_owned()));
    assert_eq!(cursor(s).as_deref(), Some(machine));
}

#[test]
fn a_filter_shows_machines_with_every_tag_and_alone_clears() {
    let mut s = settled();
    filter(&mut s, "tag=k8s");
    assert_eq!(listed(&s), ["bravo", "delta", "golf"]);
    filter(&mut s, "tag=k8s tag=k8s-server");
    assert_eq!(listed(&s), ["bravo", "golf"]);
    filter(&mut s, "");
    assert_eq!(listed(&s), ALL);
    assert_eq!(s.view().list.filter.len(), 0);
}

#[test]
fn a_hidden_cursor_goes_to_the_nearest_shown_machine_and_a_shown_one_stays() {
    let mut s = settled();
    put(&mut s, "echo");
    filter(&mut s, "tag=k8s");
    // delta and golf are both one away: the one below.
    assert_eq!(cursor(&s).as_deref(), Some("golf"));
    put(&mut s, "bravo");
    filter(&mut s, "tag=k8s-server");
    assert_eq!(cursor(&s).as_deref(), Some("bravo"));
    filter(&mut s, "tag=base");
    assert_eq!(cursor(&s).as_deref(), Some("alfa"));
}

#[test]
fn moves_and_searches_pass_over_hidden_machines() {
    let mut s = settled();
    filter(&mut s, "tag=k8s-server");
    s.send(Event::MoveTop);
    assert_eq!(cursor(&s).as_deref(), Some("bravo"));
    s.send(Event::MoveDown(1));
    assert_eq!(cursor(&s).as_deref(), Some("golf"));
    s.send(Event::MoveDown(9));
    s.send(Event::MoveUp(1));
    assert_eq!(cursor(&s).as_deref(), Some("bravo"));
    s.send(Event::HalfPageDown(10));
    s.send(Event::MoveBottom);
    assert_eq!(cursor(&s).as_deref(), Some("golf"));
    // "l" is in alfa, delta and golf; only golf is shown.
    s.send(Event::Search("l".to_owned()));
    for event in [Event::SearchNext, Event::SearchPrevious] {
        s.send(event);
        assert_eq!(cursor(&s).as_deref(), Some("golf"));
    }
    let matches = s.view().search.unwrap().matches;
    assert_eq!(matches, [4], "indices into the report, shown ones only");
    s.send(Event::Select("echo".to_owned()));
    assert_eq!(cursor(&s).as_deref(), Some("golf"), "not a hidden one");
}

#[test]
fn a_group_lists_under_headings_that_the_cursor_passes_over() {
    let mut s = settled();
    put(&mut s, "echo");
    group(&mut s, "k8s-master k8s-server");
    assert_eq!(
        listed(&s),
        [
            "[k8s-master]",
            "delta",
            "[k8s-server]",
            "bravo",
            "golf",
            "[other]",
            "alfa",
            "echo"
        ]
    );
    assert_eq!(
        cursor(&s).as_deref(),
        Some("echo"),
        "grouping hides nothing"
    );
    s.send(Event::MoveTop);
    assert_eq!(cursor(&s).as_deref(), Some("delta"));
    // `4gg` is the fourth machine, whatever headings lie between.
    s.send(Event::MoveDown(3));
    assert_eq!(cursor(&s).as_deref(), Some("alfa"));
    s.send(Event::MoveUp(2));
    assert_eq!(cursor(&s).as_deref(), Some("bravo"));
    filter(&mut s, "tag=k8s");
    assert_eq!(
        listed(&s),
        ["[k8s-master]", "delta", "[k8s-server]", "bravo", "golf"]
    );
    group(&mut s, "");
    assert_eq!(listed(&s), ["bravo", "delta", "golf"]);
}

#[test]
fn nearest_is_as_the_list_is_ordered() {
    let mut s = settled();
    group(&mut s, "k8s-master k8s-server");
    // Listed: delta, bravo, golf, alfa, echo. From alfa the nearest k8s one is golf.
    put(&mut s, "alfa");
    filter(&mut s, "tag=k8s");
    assert_eq!(cursor(&s).as_deref(), Some("golf"));
}

#[test]
fn an_unknown_tag_is_refused_and_nothing_changes() {
    let mut s = settled();
    filter(&mut s, "tag=k8s");
    group(&mut s, "k8s-server");
    put(&mut s, "golf");
    let before = listed(&s);
    for event in [
        Event::Filter(words("tag=base tag=nope")),
        Event::Group(words("base nope")),
    ] {
        s.send(event);
        assert_eq!(
            s.view().notice.as_deref(),
            Some("no tag nope; tags: base, k8s, k8s-master, k8s-server")
        );
        assert_eq!(listed(&s), before);
        assert_eq!(cursor(&s).as_deref(), Some("golf"));
    }
    filter(&mut s, "k8s");
    assert!(s.view().notice.unwrap().contains("tag=<name>"));
    assert_eq!(listed(&s), before);
}

#[test]
fn an_empty_list_has_no_cursor_and_no_key_of_one_machine_does_anything() {
    let mut s = settled();
    put(&mut s, "delta");
    filter(&mut s, "tag=base tag=k8s");
    assert_eq!(s.view().list.rows.len(), 0);
    assert_eq!(cursor(&s), None);
    for event in [
        Event::MoveDown(1),
        Event::MoveTop,
        Event::MoveBottom,
        Event::Search("delta".to_owned()),
        Event::SearchNext,
        Event::UpdateSelected,
        Event::BuildSelected,
        Event::RebootSelected,
        Event::ShellSelected,
        Event::ToggleFreeze,
        Event::Journal,
        Event::History,
        Event::Vars,
        Event::Inspect(InspectEvent::Open),
        Event::AccessViewOpened,
        Event::Rollback,
    ] {
        let what = format!("{event:?}");
        s.send(event);
        let v = s.view();
        assert_eq!(cursor(&s), None, "{what}");
        assert!(v.confirm.is_none(), "{what}: {:?}", v.confirm);
        assert!(
            v.journal.is_none() && v.history.is_none() && v.vars.is_none() && v.inspector.is_none(),
            "{what}"
        );
        assert!(
            s.preflights.is_empty()
                && s.actions.is_empty()
                && s.shells.is_empty()
                && s.freezes.is_empty()
                && s.journals.is_empty()
                && s.vars.is_empty()
                && s.timelines.is_empty()
                && s.inspects.is_empty()
                && s.accesses.is_empty(),
            "{what} asked for something"
        );
    }
    // Clearing gives the cursor back.
    filter(&mut s, "");
    assert_eq!(cursor(&s).as_deref(), Some("delta"));
}

#[test]
fn an_open_view_closes_when_its_machine_is_hidden() {
    let mut s = settled();
    put(&mut s, "alfa");
    s.send(Event::Journal);
    assert!(s.view().journal.is_some());
    filter(&mut s, "tag=k8s");
    assert!(s.view().journal.is_none());
}

#[test]
fn an_open_question_keeps_its_machine() {
    let mut s = settled();
    put(&mut s, "alfa");
    s.send(Event::UpdateSelected);
    let mut checks = s.take_preflight();
    assert_eq!(checks.operation.machine, "alfa");
    // The filter changes while the checks run, then while the question is open.
    filter(&mut s, "tag=k8s");
    s.resolve(&mut checks, clean_preflight());
    let question = s.view().confirm.expect("the question").question;
    assert!(question.contains("alfa"), "{question}");
    filter(&mut s, "tag=k8s-master");
    assert_eq!(s.view().confirm.unwrap().question, question);
    s.send(Event::ConfirmAnswer(true));
    assert_eq!(s.take_action().operation.machine, "alfa");
}

#[test]
fn the_update_of_all_covers_hidden_machines_and_says_how_many() {
    let mut s = settled();
    filter(&mut s, "tag=k8s-master");
    s.send(Event::UpdateAll);
    while !s.trees.is_empty() {
        let mut tree = s.trees.remove(0);
        s.resolve(&mut tree, Err("not looked at".to_owned()));
    }
    let q = s.view().confirm.expect("the plan");
    assert_eq!(q.kind, ConfirmKind::UpdateAll);
    // alfa, bravo, delta and golf are in the plan (echo does not answer); delta is shown.
    assert_eq!(q.lines[0], "filter on: 3 hidden machines are in this plan");
    assert_eq!(q.lines[1], "update 4 machines:");
    for (tags, line) in [
        ("tag=k8s", "filter on: 1 hidden machine is in this plan"),
        ("tag=all", "filter on: 0 hidden machines are in this plan"),
        ("", "update 4 machines:"),
    ] {
        filter(&mut s, tags);
        assert_eq!(s.view().confirm.unwrap().lines[0], line);
    }
}

#[test]
fn hidden_trouble_is_counted() {
    let mut s = settled();
    assert_eq!(s.view().list.hidden_trouble, 0);
    filter(&mut s, "tag=k8s");
    assert_eq!(s.view().list.hidden_trouble, 2, "alfa's unit, echo silent");
    filter(&mut s, "tag=base");
    assert_eq!(s.view().list.hidden_trouble, 0, "both are shown");
}

#[test]
fn a_refresh_scans_every_machine_and_keeps_the_filter() {
    let mut s = settled();
    filter(&mut s, "tag=k8s");
    put(&mut s, "golf");
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(FLEET)));
    assert_eq!(s.probes.len(), ALL.len(), "hidden machines are probed too");
    assert_eq!(listed(&s), ["bravo", "delta", "golf"]);
    assert_eq!(cursor(&s).as_deref(), Some("golf"));

    // The tag goes from the fleet: an empty list, and the cursor comes back with it.
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    let gone = FLEET.replace("\"k8s\", ", "");
    s.resolve(&mut list, Ok(inventory(&gone)));
    assert_eq!(cursor(&s), None);
    s.send(Event::Refresh);
    let mut list = s.take_inventory();
    s.resolve(&mut list, Ok(inventory(FLEET)));
    assert_eq!(cursor(&s).as_deref(), Some("golf"));
}

#[test]
fn a_tag_is_not_accepted_before_the_list_is_there() {
    let mut s = Shell::new();
    s.send(Event::Start(config()));
    filter(&mut s, "tag=k8s");
    assert!(s.view().notice.unwrap().contains("no machines are listed"));
    assert_eq!(s.view().list.filter.len(), 0);
}
