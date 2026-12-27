//! Recorded generator grammar, checked before replay creates or executes anything.

use anyhow::{Result, bail, ensure};

use super::{Step, Tool};

pub(super) fn validate(step: &Step) -> Result<()> {
    let command = step.args.first().map(String::as_str).unwrap_or_default();
    let (required, values, switches): (usize, &[&str], &[&str]) = match (step.tool, command) {
        (Tool::Cli, "add") => (2, &["--shells", "--description"], &["--from-template"]),
        (Tool::Cli, "add-shell") => (2, &[], &[]),
        (Tool::Cli, "add-client") | (Tool::Xtask, "add-database") => (1, &[], &[]),
        (Tool::Cli, "rename") => (0, &[], &[]),
        (Tool::Xtask, "add-auth-oidc") => (1, &["--issuer", "--audience"], &["--web"]),
        // The issuer writes a migration named by its version, recorded so replay writes the same file.
        // `--web` adds the sign-in pages; on an issuer that has none, it is all a run installs.
        (Tool::Xtask, "add-auth-accounts") => (1, &["--timestamp"], &["--web"]),
        (Tool::Xtask, "new-migration") => (2, &["--table", "--field", "--timestamp"], &[]),
        (Tool::Xtask, "new-feature") => (2, &["--table"], &[]),
        (Tool::Xtask, "new-domain") => (3, &[], &[]),
        (Tool::Xtask, "new-rpc") => (3, &["--field", "--response-field"], &[]),
        _ => bail!(
            "recipe command is not a recorded generator: {:?} {:?}",
            step.tool,
            step.args
        ),
    };
    let mut positional = [""; 3];
    let mut count = 0;
    let mut args = step.args.iter().skip(1);
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if !positional_only && arg == "--" {
            positional_only = true;
        } else if !positional_only && arg.starts_with("--") {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
            if switches.contains(&flag) {
                ensure!(
                    inline.is_none(),
                    "recipe switch {flag} does not take a value"
                );
            } else {
                ensure!(
                    values.contains(&flag),
                    "unsupported recipe option {flag} for {command}"
                );
                let value = if let Some(value) = inline {
                    value
                } else {
                    let value = args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("recipe option {flag} needs a value"))?;
                    ensure!(
                        !value.starts_with("--"),
                        "recipe option {flag} needs a value"
                    );
                    value
                };
                if flag == "--description" {
                    description(value)?;
                } else {
                    argument(value, matches!(flag, "--issuer" | "--audience"))?;
                }
                if flag == "--table" {
                    name(value)?;
                }
                if flag == "--timestamp" {
                    validate_timestamp(value)?;
                }
                if flag == "--shells" {
                    shells(value)?;
                }
            }
        } else {
            ensure!(
                count < positional.len(),
                "too many recipe arguments for {command}"
            );
            name(arg)?;
            positional[count] = arg;
            count += 1;
        }
    }
    let required = if step.tool == Tool::Cli && command == "rename" {
        match positional[0] {
            "app" => 3,
            "org" => 2,
            _ => bail!("unsupported recipe rename: {:?}", step.args),
        }
    } else {
        required
    };
    ensure!(
        count == required,
        "recipe {command} needs {required} positional arguments, got {count}"
    );
    validate_kind(step.tool, command, &positional)
}

fn validate_kind(tool: Tool, command: &str, positional: &[&str]) -> Result<()> {
    if tool == Tool::Cli && command == "add" {
        ensure!(
            [
                "service",
                "worker",
                "lib-crate",
                "cli-app",
                "web-app",
                "crux-app",
                "platform-android",
                "platform-apple"
            ]
            .contains(&positional[0]),
            "unsupported recipe archetype {}",
            positional[0]
        );
    }
    if tool == Tool::Cli && command == "add-shell" {
        ensure!(
            ["tui", "web", "desktop"].contains(&positional[1]),
            "unsupported recipe shell {}",
            positional[1]
        );
    }
    Ok(())
}

pub(super) fn argument(value: &str, url: bool) -> Result<()> {
    // Issuer/audience URLs are configuration values, not filesystem locations.
    if url && (value.starts_with("https://") || value.starts_with("http://")) {
        return Ok(());
    }
    ensure!(
        !std::path::Path::new(value).is_absolute()
            && !value.contains('\\')
            && !value.split('/').any(|part| part == ".."),
        "recipe argument escapes the product: {value:?}"
    );
    Ok(())
}

/// `add crux-app <name> --shells tui[,desktop,web]` (RT-73): a comma list of known shells,
/// nothing else, so a replayed step can only ever choose among the shells the CLI renders.
fn shells(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .split(',')
                .all(|shell| matches!(shell, "tui" | "web" | "desktop")),
        "recipe --shells must be a comma list of tui, web and desktop: {value:?}"
    );
    Ok(())
}

/// `add <archetype> <name> --description <text>` (RT-83): prose, not a path, so the path rules
/// in [`argument`] do not apply (a description may well say `a/b` or `..`). It is written into a
/// manifest and a README, so it is held to one line; the CLI refuses the rest of what it refuses
/// (blank, padded, `TODO`) before anything is recorded.
fn description(value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && !value.chars().any(char::is_control),
        "recipe --description must be one non-empty line: {value:?}"
    );
    Ok(())
}

fn name(value: &str) -> Result<()> {
    argument(value, false)?;
    ensure!(
        !value.is_empty() && !value.starts_with('-') && !value.contains(['/', ':']) && value != ".",
        "recipe generator needs a name, not a path: {value:?}"
    );
    Ok(())
}

/// Validate a migration's UTC Gregorian date-time, without reading the clock.
///
/// # Errors
/// Refuses malformed timestamps, impossible dates and out-of-range time components.
pub fn validate_timestamp(value: &str) -> Result<()> {
    ensure!(
        value.len() == 15
            && value.as_bytes()[8] == b'_'
            && value
                .bytes()
                .enumerate()
                .all(|(index, byte)| index == 8 || byte.is_ascii_digit()),
        "timestamp must be YYYYMMDD_HHMMSS, got {value:?}"
    );
    let year: u32 = value[..4].parse()?;
    let month: u32 = value[4..6].parse()?;
    let day: u32 = value[6..8].parse()?;
    let hour: u32 = value[9..11].parse()?;
    let minute: u32 = value[11..13].parse()?;
    let second: u32 = value[13..15].parse()?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    ensure!(
        (1..=9999).contains(&year)
            && day >= 1
            && day <= days
            && hour < 24
            && minute < 60
            && second < 60,
        "timestamp is not a real UTC date-time: {value:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(tool: Tool, args: &[&str]) -> Step {
        Step {
            tool,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            inputs: Vec::new(),
        }
    }

    #[test]
    fn add_accepts_a_known_shell_list_and_nothing_else() {
        for shells in ["tui", "tui,desktop", "web,tui,desktop"] {
            validate(&step(
                Tool::Cli,
                &["add", "crux-app", "notes", "--shells", shells],
            ))
            .unwrap_or_else(|error| panic!("{shells}: {error}"));
        }
        validate(&step(
            Tool::Cli,
            &["add", "crux-app", "notes", "--shells=tui"],
        ))
        .expect("inline");
        for shells in ["", "tui,", "tui,gtk", "../tui", "tui;rm"] {
            assert!(
                validate(&step(
                    Tool::Cli,
                    &["add", "crux-app", "notes", "--shells", shells]
                ))
                .is_err(),
                "{shells:?} must be refused"
            );
        }
    }

    #[test]
    fn add_records_a_description_as_prose_on_one_line() {
        for text in [
            "Billing rules.",
            "Talks to a/b and ../c, in prose.",
            "C:\\ledger",
        ] {
            validate(&step(
                Tool::Cli,
                &["add", "lib-crate", "billing", "--description", text],
            ))
            .unwrap_or_else(|error| panic!("{text:?}: {error}"));
        }
        validate(&step(
            Tool::Cli,
            &["add", "lib-crate", "billing", "--description=One line."],
        ))
        .expect("inline");
        for text in ["", "  ", "two\nlines"] {
            assert!(
                validate(&step(
                    Tool::Cli,
                    &["add", "lib-crate", "billing", "--description", text]
                ))
                .is_err(),
                "{text:?} must be refused"
            );
        }
    }

    #[test]
    fn only_recorded_generators_and_non_escaping_arguments_are_accepted() {
        for args in [
            vec!["new", "../escaped-product"],
            vec!["check"],
            vec!["replay"],
            vec!["add", "service", "../outside"],
            vec!["rename", "app", "old", "/outside"],
            vec!["rename", "app", "old", "C:\\outside"],
        ] {
            assert!(validate(&step(Tool::Cli, &args)).is_err(), "{args:?}");
        }
        for args in [
            vec!["check"],
            vec!["deny", "--fix"],
            vec!["new-feature", "../outside", "lake"],
            vec!["new-migration", "api", "create_lakes", "--table=../outside"],
            vec!["add-auth-oidc", "api", "--audience", "/outside"],
            vec![
                "add-auth-accounts",
                "../outside",
                "--timestamp",
                "20261115_120000",
            ],
            vec!["add-auth-accounts", "api", "--timestamp", "20991399_999999"],
            // A switch takes no value.
            vec!["add-auth-accounts", "api", "--web=yes"],
        ] {
            assert!(validate(&step(Tool::Xtask, &args)).is_err(), "{args:?}");
        }
        for (tool, args) in [
            (
                Tool::Cli,
                vec!["add", "platform-android", "billing", "--from-template"],
            ),
            (Tool::Cli, vec!["add-shell", "billing", "tui"]),
            (Tool::Cli, vec!["rename", "org", "io.example"]),
            (
                Tool::Xtask,
                vec![
                    "add-auth-oidc",
                    "api",
                    "--issuer=https://id.example.org/path",
                    "--audience",
                    "https://api.example.org",
                ],
            ),
            (
                Tool::Xtask,
                vec!["add-auth-accounts", "api", "--timestamp", "20261115_120000"],
            ),
            (
                Tool::Xtask,
                vec![
                    "add-auth-accounts",
                    "api",
                    "--web",
                    "--timestamp",
                    "20261115_120000",
                ],
            ),
            (
                Tool::Xtask,
                vec![
                    "new-migration",
                    "api",
                    "create_lakes",
                    "--timestamp",
                    "20240229_235959",
                    "--field",
                    "a:string",
                ],
            ),
        ] {
            validate(&step(tool, &args)).expect("recorded generator");
        }
    }

    #[test]
    fn migration_versions_obey_calendar_and_time_boundaries() {
        for value in [
            "19700101_000000",
            "20000229_235959",
            "20240229_123456",
            "99991231_235959",
        ] {
            validate_timestamp(value).expect(value);
        }
        for value in [
            "20991399_999999",
            "19000229_000000",
            "21000229_000000",
            "20230229_000000",
            "20240431_000000",
            "20240001_000000",
            "20240100_000000",
            "00000101_000000",
            "20240101_240000",
            "20240101_006000",
            "20240101_000060",
            "20240101_00000x",
        ] {
            assert!(validate_timestamp(value).is_err(), "{value}");
        }
    }
}
