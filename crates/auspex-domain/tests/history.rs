//! The generations script, run by a real `sh` over a temporary profile directory, and what the
//! parser makes of answers that are torn, huge, empty or hostile.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use auspex_domain::history::{
    Ended, Entry, Kind, MAX_GENERATIONS, generations_script, generations_script_at, made_by,
    parse_generations, utc,
};
use auspex_domain::observe::StorePath;

const HASH: &str = "0123456789abcdfghijklmnpqrsvwxy";

fn store(n: u64) -> String {
    format!("/nix/store/{HASH}{}-nixos-system-{n}", n % 10)
}

fn fresh(case: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("history-{case}-{}", std::process::id()));
    // A run that was killed may have left one, under a process id that came round again.
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn has_sh() -> bool {
    let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|d| d.join("sh").is_file());
    assert!(found || std::env::var_os("NIX_BUILD_TOP").is_none());
    found
}

/// Runs the script over `<root>/profiles` and `<root>/run`; the temporary store reads back as
/// `/nix/store`.
fn run(root: &Path) -> String {
    let script = generations_script_at(
        root.join("profiles").to_str().unwrap(),
        root.join("run").to_str().unwrap(),
    );
    let out = Command::new("sh").arg("-c").arg(&script).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .replace(&format!("{}/nix", root.display()), "/nix")
}

fn link_generation(root: &Path, n: u64) -> PathBuf {
    let target = PathBuf::from(format!("{}{}", root.display(), store(n)));
    fs::create_dir_all(&target).unwrap();
    symlink(&target, root.join(format!("profiles/system-{n}-link"))).unwrap();
    target
}

#[test]
fn the_script_reads_a_profile_directory() {
    if !has_sh() {
        return;
    }
    let root = fresh("reads");
    fs::create_dir_all(root.join("profiles")).unwrap();
    fs::create_dir_all(root.join("run")).unwrap();
    let nine = link_generation(&root, 9);
    let ten = link_generation(&root, 10);
    // No trailing newline, as NixOS writes it.
    fs::write(ten.join("nixos-version"), "26.05.abc").unwrap();
    fs::create_dir_all(ten.join("sw/bin")).unwrap();
    fs::write(
        ten.join("sw/bin/nixos-version"),
        "#!/bin/sh\ncat <<'EOF'\n{\"configurationRevision\":\"c0ffee1\",\"nixosVersion\":\"26.05\"}\nEOF\n",
    )
    .unwrap();
    fs::write(nine.join("darwin-version"), "25.11\n").unwrap();
    // As nix-darwin writes it: `pkgs.formats.json` runs `jq .`, a space after each colon.
    fs::write(
        nine.join("darwin-version.json"),
        "{\n  \"configurationRevision\": \"beef123\",\n  \"darwinLabel\": \"25.11\",\n  \
         \"darwinRevision\": \"0f0f0f0\",\n  \"nixpkgsRevision\": \"a1a1a1a\"\n}\n",
    )
    .unwrap();
    symlink("system-10-link", root.join("profiles/system")).unwrap();
    symlink(&ten, root.join("run/current-system")).unwrap();
    symlink(&nine, root.join("run/booted-system")).unwrap();
    // Not generations.
    symlink(&nine, root.join("profiles/system-x-link")).unwrap();
    fs::write(root.join("profiles/system-3-link"), "a file").unwrap();

    let read = parse_generations(&run(&root)).unwrap();
    assert_eq!(read.older, 0);
    assert_eq!(read.profile, Some(10));
    assert_eq!(read.current, StorePath::new(store(10)).ok());
    assert_eq!(read.booted, StorePath::new(store(9)).ok());
    assert!(read.now.is_some());
    let got: Vec<_> = read
        .list
        .iter()
        .map(|g| {
            assert!(g.made.is_some());
            (
                g.number,
                g.store.as_ref().map(StorePath::as_str).map(str::to_owned),
                g.version.clone(),
                g.revision.clone(),
            )
        })
        .collect();
    let text = |s: &str| Some(s.to_owned());
    assert_eq!(
        got,
        [
            (10, text(&store(10)), text("26.05.abc"), text("c0ffee1")),
            (9, text(&store(9)), text("25.11"), text("beef123")),
        ]
    );
}

#[test]
fn an_empty_or_missing_profile_directory_has_no_generations() {
    if !has_sh() {
        return;
    }
    let root = fresh("empty");
    let read = parse_generations(&run(&root)).unwrap();
    assert_eq!((read.list.len(), read.older, read.profile), (0, 0, None));
}

#[test]
fn the_newest_are_listed_and_the_rest_counted() {
    if !has_sh() {
        return;
    }
    let root = fresh("many");
    fs::create_dir_all(root.join("profiles")).unwrap();
    for n in 1..=(MAX_GENERATIONS as u64 + 5) {
        link_generation(&root, n);
    }
    let read = parse_generations(&run(&root)).unwrap();
    assert_eq!(read.list.len(), MAX_GENERATIONS);
    assert_eq!(read.older, 5);
    assert_eq!(read.list[0].number, 105);
    assert_eq!(read.list.last().unwrap().number, 6);
}

#[test]
fn the_products_script_names_the_real_profiles() {
    let script = generations_script();
    assert!(script.contains("\ndir='/nix/var/nix/profiles'\nrun='/run'\n"));
    assert!(!script.contains("nix-env"));
}

fn answer(total: u64, rows: &[&str]) -> String {
    let mut out = format!("motd\nauspex_generations=1\nnow=100\ntotal={total}\n");
    for row in rows {
        out.push_str("g=");
        out.push_str(row);
        out.push('\n');
    }
    out.push_str("auspex_end=1\n");
    out
}

#[test]
fn a_torn_answer_is_incomplete_not_shorter() {
    let row = format!("2\t5\t{}\t\t\t\t\t1", store(2));
    let whole = answer(2, &[&row, &row.replacen('2', "1", 1)]);
    assert_eq!(parse_generations(&whole).unwrap().list.len(), 2);
    // Cut anywhere after the marker line.
    for end in whole.find("now=").unwrap()..whole.len() - 1 {
        assert!(
            parse_generations(&whole[..end]).is_err(),
            "{:?}",
            &whole[..end]
        );
    }
    // All there but one row.
    let short = answer(2, &[&row]);
    assert!(
        parse_generations(&short)
            .unwrap_err()
            .contains("incomplete")
    );
}

#[test]
fn huge_empty_and_hostile_answers_are_refused_or_made_safe() {
    for bad in ["", "hello\n", "auspex_generations=1\n"] {
        assert!(parse_generations(bad).is_err(), "{bad:?}");
    }
    let rows: Vec<String> = (0..=MAX_GENERATIONS as u64)
        .rev()
        .map(|n| format!("{}\t\t\t\t\t\t\t0", n + 1))
        .collect();
    let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    // Refused at the row over the cap, not once they are all held and counted.
    assert_eq!(
        parse_generations(&answer(500, &rows)).unwrap_err(),
        "the answer is not one auspex can read"
    );
    for bad in [
        "x\t\t\t\t\t\t\t1",
        "-1\t\t\t\t\t\t\t1",
        "1\t\t\t\t\t\t1",
        "1\t\t\t\t\t\t\t1\t",
        "99999999999999999999999\t\t\t\t\t\t\t1",
    ] {
        assert!(parse_generations(&answer(1, &[bad])).is_err(), "{bad:?}");
    }
    let extra = answer(0, &[]).replace("now=100", "evil=1");
    assert!(parse_generations(&extra).is_err(), "an unknown key");
    let long = "v".repeat(500);
    let row = format!("1\t9e99\t/etc/passwd\t\u{1b}[31mred\u{202e}\t{long}\t\t\t1");
    let read = parse_generations(&answer(1, &[&row])).unwrap();
    let g = &read.list[0];
    assert_eq!((g.made, g.store.as_ref()), (None, None));
    assert_eq!(g.version.as_deref(), Some("red"));
    assert_eq!(g.revision.as_ref().unwrap().len(), 64);
    // Twice the same number is not a list of generations.
    assert!(parse_generations(&answer(2, &["1\t\t\t\t\t\t\t1", "1\t\t\t\t\t\t\t1"])).is_err());
}

#[test]
fn a_login_that_cannot_read_the_profiles_is_not_no_generations() {
    let said = answer(0, &[]).replace("now=100", "unreadable=1");
    assert_eq!(
        parse_generations(&said).unwrap_err(),
        "this login cannot read the profiles"
    );
}

#[test]
fn the_clock_is_said_only_when_it_differs() {
    let mut read = parse_generations(&answer(0, &[])).unwrap();
    read.compare_clock(100 + 120);
    assert_eq!(read.clock_ahead, None);
    read.compare_clock(100 + 121);
    assert_eq!(read.clock_ahead, Some(-121));
}

fn deploy(system: Option<u64>, commit: Option<&str>, dirty: Option<bool>) -> Entry {
    Entry {
        kind: Kind::Deploy,
        started: 1,
        finished: Some(2),
        result: Some(Ended::Succeeded),
        who: "w".to_owned(),
        host: "h".to_owned(),
        commit: commit.map(str::to_owned),
        dirty,
        system: system.map(|n| StorePath::new(store(n)).unwrap()),
        closure_bytes: None,
    }
}

#[test]
fn a_row_names_a_generation_by_path_or_clean_commit_only() {
    let rows = [
        format!("3\t1\t{}\t\tabc1\t\t\t1", store(3)),
        format!("2\t1\t{}\t\tdef2\t\t\t1", store(2)),
    ];
    let generations = parse_generations(&answer(2, &[&rows[0], &rows[1]])).unwrap();
    let names = |e: &Entry| made_by(e, &generations);
    assert_eq!(
        names(&deploy(Some(2), Some("abc1"), Some(false))),
        [2],
        "the path wins"
    );
    assert_eq!(
        names(&deploy(Some(7), Some("abc1"), Some(false))),
        [] as [u64; 0],
        "a path that is not listed: its generation is gone, not another one of the commit"
    );
    assert_eq!(names(&deploy(None, Some("abc1"), Some(false))), [3]);
    assert_eq!(
        names(&deploy(None, Some("abc1"), None)),
        [] as [u64; 0],
        "a tree of unknown state is not a clean one"
    );
    assert!(
        names(&deploy(None, Some("abc1"), Some(true))).is_empty(),
        "dirty"
    );
    assert_eq!(
        names(&deploy(None, None, None)),
        [] as [u64; 0],
        "never by time"
    );
    let mut build = deploy(Some(2), None, None);
    build.kind = Kind::Build;
    assert_eq!(names(&build), [] as [u64; 0]);
}

#[test]
fn times_are_utc_text() {
    assert_eq!(utc(0), "1970-01-01 00:00Z");
    assert_eq!(utc(1_798_675_199), "2026-12-30 23:59Z");
    assert_eq!(utc(951_782_400), "2000-02-29 00:00Z");
}

#[test]
fn a_path_with_a_quote_in_it_is_one_word_of_the_script() {
    let script = generations_script_at("/it's $(x)\n", "/run");
    assert!(
        script.contains("\ndir='/it'\\''s $(x)\n'\nrun='/run'\n"),
        "{script}"
    );
}
