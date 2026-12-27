//! Repository tooling.
//!
//! The monorepo's conventions are enforced by layout rather than by a registry — a crate
//! is a workspace member because of where it sits, not because something lists it. That
//! keeps adding an app free, but it means a handful of rules have to be checked rather
//! than assumed. This binary is where those checks live.

mod adr;
mod advisory_pr;
mod api;
mod deny;
mod deps_base;
mod gates;
mod i18n_resources;
mod invariants;
mod platform;
mod rename;
mod repo;
mod scaffold;
mod swift_keywords;
mod versions;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use xtask::{cargo_lock, locks, recipe, upgrade_notes};

#[derive(Parser)]
#[command(name = "xtask", about = "Repository tooling", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Print what each check contributed to the count, before the summary
    ///
    /// `global` so it can be typed where it reads naturally — `cargo xtask check
    /// --breakdown` — rather than only before the subcommand. A flag rather than an
    /// environment variable because `--help` is where someone looks for it, and the
    /// throwaway versions of this that `XTASK_BREAKDOWN` served were thrown away twice
    /// precisely because nothing advertised them (RT-16).
    #[arg(long, global = true)]
    breakdown: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Run every repository check (versions + invariants)
    Check,
    /// Verify Cargo, Gradle and rust-toolchain agree with versions.toml
    CheckVersions,
    /// Verify the workspace layout conventions hold
    CheckInvariants,
    /// Verify docs/upgrading.md only gained entries since a base commit
    ///
    /// The half of the upgrade-notes invariant that needs history, so it runs on the host beside
    /// `proto::breaking`, against the same base; `cargo xtask check` holds the other half
    /// (`tools/xtask/src/upgrade_notes.rs`).
    CheckUpgradeNotes(UpgradeNotes),
    /// Run the supply-chain gate, and on failure say which of its two answers it needs
    ///
    /// `just deny` runs this, and `jobs::supply_chain` runs `just deny` on every push and on the
    /// daily advisories schedule, so the line reaches a laptop and a notification from one
    /// implementation. cargo-deny's own output and exit status pass through untouched and the
    /// triage is added underneath, only on failure: findings counted by kind —
    /// `vulnerability` against `unmaintained`, which is cargo-deny's own `fields.code` — and for
    /// each whether its solution note names something to move to. What it does not do is choose:
    /// which kind gets a `deny.toml` `ignore` entry is prose in `deny.toml`, and re-implementing
    /// that here would be the second parse of one rule this repository keeps paying for. See
    /// `tools/xtask/src/deny.rs`.
    Deny {
        /// Run the bump when the verdict is unambiguous, instead of only reporting it
        ///
        /// Acts only when every finding is a `vulnerability` naming a fix and the triage lost
        /// nothing: one `cargo update -p <crate>` per crate, then the gate again. Green leaves the
        /// new `Cargo.lock` on disk and reports the whole diff's shape; still red restores the
        /// lockfile byte for byte and prints the verdict it would have printed anyway. Anything
        /// else changes nothing, which is the common case — `unmaintained` findings are a
        /// `deny.toml` decision this must not make.
        ///
        /// Off by default, and it never makes a green run say anything.
        #[arg(long)]
        fix: bool,
    },
    /// Turn the bump `deny --fix` left behind into a branch and a pull request
    ///
    /// The second act, and the only step in the nightly that holds a credential: `deny --fix`
    /// rewrites `Cargo.lock` in the checkout and writes its record under `target/`, and this reads
    /// both, deduplicates against the forge's *open* pull requests, pushes a branch to the bot's
    /// fork and opens one here from it.
    /// It never merges — ADR 0023 settled that, and the pull request body says so where a person
    /// will read it. Needs `ADVISORY_PR_TOKEN` plus the `GITHUB_*` variables a Forgejo job sets;
    /// on a laptop, where the bump is real and the publishing is not, it fails naming what is
    /// missing rather than quietly opening nothing.
    ///
    /// Takes no paths: it reads the record and the lockfile from where `deny --fix` wrote them,
    /// which is the only place they exist.
    AdvisoryPr,
    /// Print one value from versions.toml, e.g. `tools.boltffi`
    Version {
        /// Dotted key path into versions.toml
        key: String,
    },
    /// Generate Android/Apple localization resources from the i18n locale tree
    I18nResources {
        /// The app that owns the platform project
        app: String,
        /// Which platform's resources to generate
        platform: platform::Platform,
    },
    /// Scaffold a migration inside a service, and register it with its `Migrator`
    NewMigration {
        /// The service that owns the schema
        service: String,
        /// Migration name, in `snake_case`, e.g. `create_lakes`
        name: String,
        /// Table to create. Inferred from a `create_<table>` name when omitted.
        #[arg(long)]
        table: Option<String>,
        /// A column, as `name:type` — `string`, `bool`, `int32`, `int64`, `double` or
        /// `bytes`, with `?` for nullable. Repeatable.
        #[arg(long = "field")]
        fields: Vec<String>,
        /// Exact migration version (UTC `YYYYMMDD_HHMMSS`); resolved once when omitted.
        #[arg(long)]
        timestamp: Option<String>,
    },
    /// Scaffold a feature slice: contract, domain types, conversions and service impl
    NewFeature {
        /// The service to add it to
        service: String,
        /// Feature name, in kebab-case, e.g. `lake`
        name: String,
        /// Table the rows live in. Defaults to the pluralised feature name.
        #[arg(long)]
        table: Option<String>,
    },
    /// Print what `new-feature` reads from a sea-orm entity file (one line per column)
    ///
    /// Hidden: `check-archetypes` runs it on sea-orm-cli's real output and on the committed
    /// fixture and compares the two (RT-51). Reads; writes nothing.
    #[command(hide = true)]
    EntityFields {
        /// A `src/entities/<table>.rs`, as sea-orm-cli writes it
        path: std::path::PathBuf,
    },
    /// Add one method to an existing feature: rpc, messages, domain types, handler, auth
    NewRpc {
        /// The service that owns the feature
        service: String,
        /// The feature the method belongs to, e.g. `lake`
        feature: String,
        /// The method, in kebab-case — `archive-lake` becomes `rpc ArchiveLake`
        name: String,
        /// A request field, as `name:type` — `string`, `bool`, `int32`, `int64`, `double`
        /// or `bytes`, with `?` for optional and `[]` for repeated. Repeatable.
        ///
        /// From the command line rather than from the entity, unlike `new-feature`: a
        /// method's request is not a row. A `ListLakesRequest` carries a page token.
        #[arg(long = "field")]
        fields: Vec<String>,
        /// A response field, in the same spelling. Repeatable.
        ///
        /// Its own list because a method's answer is not its question. An empty response
        /// message is both legal and common, so there is no default to infer.
        #[arg(long = "response-field")]
        response_fields: Vec<String>,
    },
    /// Scaffold one more DTO on an existing feature, from its contract
    NewDomain {
        /// The service that owns the feature
        service: String,
        /// The feature, e.g. `lake`
        feature: String,
        /// The payload, in kebab-case, named for its RPC — `update-lake` reads
        /// `UpdateLakeRequest`
        name: String,
    },
    /// Install the schema plumbing into a service scaffolded without one
    AddDatabase {
        /// The service
        service: String,
    },
    /// Verify OIDC access tokens in a service, in place of the shipped verifier that accepts nobody
    ///
    /// Writes `crates/oidc` if the repository has none, then wires the service: an `[auth]`
    /// section whose validation stops startup without an issuer, the dependency, the verifier in
    /// `main.rs`, and a test that drives `Whoami` through the real router. Nothing changes in a
    /// product until this is run (`docs/adr/0027`). Readiness is not touched: a provider outage
    /// must not take replicas out of rotation.
    AddAuthOidc {
        /// The service
        service: String,
        /// The development issuer, written to `config/<service>.local.toml`
        ///
        /// Never the committed base file, which is baked into the image: a deployment names its
        /// own issuer in `APP__AUTH__ISSUER`, and the service refuses to start without one.
        #[arg(long)]
        issuer: Option<String>,
        /// What a token's `aud` must contain, when it is not the product's name
        ///
        /// Defaults to `[publish].project` in `versions.toml`.
        #[arg(long)]
        audience: Option<String>,
        /// Install the BFF (Backend For Frontend) for browser login through the service.
        ///
        /// Embeds the `bff` module in `crates/oidc`, wires `/auth/*` routes into the service,
        /// and adds cookie encryption key configuration.
        #[arg(long)]
        web: bool,
    },
    /// Make a service the product's own token issuer: accounts, passwords, refresh families
    ///
    /// Writes `crates/accounts` (and `crates/oidc`, whose local verifier checks the tokens) if the
    /// repository has none, `proto/auth/v1/auth.proto`, and into the service: the accounts schema,
    /// the SQL store, `auth.v1.AuthService`, `/.well-known/jwks.json`, the `[auth]` section and the
    /// verifier in place of `NoIdentities` (`docs/adr/0031`). Requires `add-database`; refuses a
    /// service that ran `add-auth-oidc`. Generates no key: a deployment supplies one.
    AddAuthAccounts {
        /// The service
        service: String,
        /// Exact version of the accounts migration (UTC `YYYYMMDD_HHMMSS`); resolved once when
        /// omitted, and recorded, so a replay writes the same migration file.
        #[arg(long)]
        timestamp: Option<String>,
        /// Also serve the issuer's own sign-in pages and ADR 0029's session cookie at `/auth/*`
        ///
        /// On a service that is already the issuer, installs only that: the recipe then holds
        /// both runs, and replaying them writes what one `--web` run writes. The recorded
        /// `--timestamp` is accepted and unused, as no migration is written.
        #[arg(long)]
        web: bool,
    },
    /// Start the next architecture decision record, numbered and wired into its index
    ///
    /// The number is the next free one (`crate::adr::next_number`), the filename is the title
    /// kebab-cased, the sections are the shape the records above it use, and the row in
    /// `docs/adr/README.md` is written in the same breath as the file — because a record whose
    /// index row silently failed to land is a record nobody reads.
    ///
    /// What it does not do is prevent two open branches from picking the same next free number.
    /// Nothing run in one branch can: neither branch knows the other exists. That collision is
    /// caught at merge by `decision_records_are_numbered`, which is the half of this ticket that
    /// earns its place.
    NewAdr {
        /// The title, as its `# NNNN.` heading should read. Kebab-cased into the filename.
        title: String,
        /// The date to stamp it with, as `YYYY-MM-DD`. Today, when omitted.
        ///
        /// For the common case of a record written after the decision it records: every amendment
        /// in `docs/adr/` is dated to the day it was measured, and backdating by editing the file
        /// afterwards is how a date gets copied from the record above it and wrong.
        #[arg(long)]
        date: Option<String>,
    },
}

/// What each check contributed, printed before the summary it adds up to.
///
/// Deliberately `{:>5}` and the name alone: the output is read by diffing two runs — this
/// repository against the copy `check-template` builds, or a branch against its base — and a
/// column that lines up diffs cleanly is worth more here than one that reads prettily.
///
/// The counts are not decomposed below the top level. `crate::gates::check` is one line
/// covering several kinds of assertion, and RT-14's misattributed 12/3 split lived inside
/// exactly that line, so there is a case for going further — but a breakdown of a breakdown
/// wants a shape this does not have yet, and guessing at one before anything needs it is how
/// the shape comes out wrong. Not yet, deliberately.
fn print_breakdown(title: &str, entries: &[(&'static str, usize)]) {
    println!("  {title}, by check:");
    for (name, count) in entries {
        println!("    {count:>5}  {name}");
    }
}

fn report(title: &str, checked: usize, problems: &[String]) -> bool {
    if problems.is_empty() {
        println!("  ✓ {title}: {checked} checks passed");
        return true;
    }
    println!("  ✗ {title}: {} of {checked} checks failed", problems.len());
    for problem in problems {
        println!("      • {problem}");
    }
    false
}

/// Print one check's breakdown when asked for it, then its summary, and say whether it passed.
///
/// Extracted from the dispatch below because the three check arms are the same three steps with
/// a different title, and `Check` is those arms twice with `&` rather than an early bail. A
/// fourth check should mean one more arm and not a fourth copy of the reporting shape — and the
/// breakdown half is the part worth keeping in one place, since `--breakdown` exists precisely
/// because attributing a moving count by patching this file and throwing the patch away was done
/// twice in one week (RT-16).
fn report_check(
    title: &str,
    verbose: bool,
    checked: usize,
    problems: &[String],
    breakdown: &[(&'static str, usize)],
) -> bool {
    if verbose {
        print_breakdown(title, breakdown);
    }
    report(title, checked, problems)
}

fn main() -> Result<()> {
    run(Cli::parse(), std::env::args().skip(1).collect(), &mut Real)
}

/// What a run does to the world beyond its own bookkeeping: the generator or check, and the
/// lock refresh after it, and the tree they act on. A trait so a test can run [`run`] and see
/// which of them it called, rather than asserting a predicate and trusting `main` to act on it
/// (RT-89).
trait Effects {
    /// The tree the run records into and whose lock it refreshes. It must be the tree
    /// `dispatch` writes, so it is answered here, beside `dispatch`, and nowhere else.
    fn root(&self) -> std::path::PathBuf;
    fn dispatch(&mut self, command: Command, breakdown: bool) -> Result<Vec<recipe::Source>>;
    fn refresh_lock(&mut self, root: &std::path::Path) -> Result<()>;
}

/// The effects `main` runs with.
struct Real;

impl Effects for Real {
    /// Where every generator writes: they call `repo::root()` themselves.
    fn root(&self) -> std::path::PathBuf {
        repo::root()
    }

    fn dispatch(&mut self, command: Command, breakdown: bool) -> Result<Vec<recipe::Source>> {
        dispatch(command, breakdown)
    }

    fn refresh_lock(&mut self, root: &std::path::Path) -> Result<()> {
        cargo_lock::refresh(root)
    }
}

/// `main`'s body. `command_line` is the arguments after the program name, which a recorded
/// run records as its step.
fn run(mut cli: Cli, command_line: Vec<String>, effects: &mut impl Effects) -> Result<()> {
    let root = &effects.root();
    let breakdown = cli.breakdown;
    let recording = matches!(
        cli.command,
        Command::NewMigration { .. }
            | Command::NewFeature { .. }
            | Command::NewRpc { .. }
            | Command::NewDomain { .. }
            | Command::AddDatabase { .. }
            | Command::AddAuthOidc { .. }
            | Command::AddAuthAccounts { .. }
    ) && repo::is_product(root);
    let edits_manifests = edits_manifests(&cli.command);
    if recording {
        recipe::read(root)?;
    }
    let mut args: Vec<String> = if recording {
        command_line
            .into_iter()
            .filter(|arg| arg != "--breakdown")
            .collect()
    } else {
        Vec::new()
    };
    // Both generators that write a migration name it by the time it was made. Resolved once,
    // here, and recorded with the step, so `cli replay` writes the same file ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)).
    if let Command::NewMigration { timestamp, .. } | Command::AddAuthAccounts { timestamp, .. } =
        &mut cli.command
        && timestamp.is_none()
    {
        let resolved = api::migration_timestamp();
        if recording {
            args.extend(["--timestamp".into(), resolved.clone()]);
        }
        *timestamp = Some(resolved);
    }
    let inputs = effects.dispatch(cli.command, breakdown)?;
    // The generator's files are written, so the lock is refreshed whether or not recording works,
    // and a refresh failure does not skip the recording a replay needs.
    let refreshed = if edits_manifests {
        effects.refresh_lock(root)
    } else {
        Ok(())
    };
    if recording {
        recipe::append_with_inputs(root, recipe::Tool::Xtask, args, &inputs)?;
    }
    refreshed
}

/// A migration version `main` resolved before dispatch, for the two generators that take one.
const fn resolved(timestamp: Option<&str>) -> &str {
    timestamp.expect("timestamp resolved before dispatch")
}

/// The generators that write a `Cargo.toml` (`api/feature.rs`, `database.rs`, `auth.rs`,
/// `accounts.rs`), and so leave `Cargo.lock` to catch up (RT-76: `cargo_lock::refresh` runs after
/// each). `new-migration`, `new-rpc` and `new-domain` write sources only. A new generator that adds
/// a member or a dependency belongs here, or a product's first ci-pure fails `--locked` on it —
/// `check-archetypes` runs the next cargo call `--locked` to catch exactly that.
const fn edits_manifests(command: &Command) -> bool {
    matches!(
        command,
        Command::NewFeature { .. }
            | Command::AddDatabase { .. }
            | Command::AddAuthOidc { .. }
            | Command::AddAuthAccounts { .. }
    )
}

#[derive(Args)]
struct UpgradeNotes {
    /// The commit to compare against: CI passes its event base; locally master
    #[arg(default_value = "master")]
    base: String,
    /// Fail rather than warn when the base is not a commit in this clone
    #[arg(long)]
    require_base: bool,
}

fn dispatch(command: Command, breakdown: bool) -> Result<Vec<recipe::Source>> {
    // An arm that is one call is one line. Dispatch stays under clippy's line limit:
    // recording belongs around the command, not duplicated in each generator arm.
    match command {
        Command::NewMigration {
            service,
            name,
            table,
            fields,
            timestamp,
        } => api::new_migration(
            &service,
            &name,
            table.as_deref(),
            &fields,
            resolved(timestamp.as_deref()),
        )?,
        Command::NewFeature {
            service,
            name,
            table,
        } => {
            return api::new_feature(&service, &name, table.as_deref());
        }
        Command::NewRpc {
            service,
            feature,
            name,
            fields,
            response_fields,
        } => {
            api::new_rpc(&service, &feature, &name, &fields, &response_fields)?;
        }
        Command::NewDomain {
            service,
            feature,
            name,
        } => {
            api::new_domain(&service, &feature, &name)?;
        }
        Command::AddDatabase { service } => api::add_database(&service)?,
        Command::AddAuthOidc {
            service,
            issuer,
            audience,
            web,
        } => api::add_auth_oidc(
            &service,
            &api::AuthOptions {
                issuer,
                audience,
                web,
            },
        )?,
        Command::AddAuthAccounts {
            service,
            timestamp,
            web,
        } => api::add_auth_accounts(&service, resolved(timestamp.as_deref()), web)?,
        Command::NewAdr { title, date } => adr::new(&title, date.as_deref())?,
        Command::I18nResources { app, platform } => i18n_resources::generate(&app, platform)?,
        Command::Version { key } => {
            println!("{}", versions::get(&key)?);
        }
        Command::EntityFields { path } => print!("{}", api::entity_fields(&path)?),
        Command::Deny { fix } => deny::run(fix)?,
        Command::AdvisoryPr => advisory_pr::run()?,
        check @ (Command::Check
        | Command::CheckVersions
        | Command::CheckInvariants
        | Command::CheckUpgradeNotes(_)) => repository_check(&check, breakdown)?,
    }
    Ok(Vec::new())
}

/// The repository checks, out of [`dispatch`] to keep it under clippy's line limit: it sat at
/// exactly the limit when `check-upgrade-notes` arrived.
fn repository_check(command: &Command, breakdown: bool) -> Result<()> {
    match command {
        Command::CheckUpgradeNotes(notes) => {
            upgrade_notes::check_against_base(&repo::root(), &notes.base, notes.require_base)?;
        }
        Command::CheckVersions => {
            let r = versions::check()?;
            if !report_check("versions", breakdown, r.checked, &r.problems, &r.breakdown) {
                bail!("version drift detected");
            }
        }
        Command::CheckInvariants => {
            let r = invariants::check()?;
            if !report_check(
                "invariants",
                breakdown,
                r.checked,
                &r.problems,
                &r.breakdown,
            ) {
                bail!("layout invariants violated");
            }
        }
        Command::Check => {
            let v = versions::check()?;
            let i = invariants::check()?;
            // `&` and not `&&`: both reports are printed, because a repository with version drift
            // and a broken layout has two things to fix and one print of each is the whole point
            // of running them together.
            let ok = report_check("versions", breakdown, v.checked, &v.problems, &v.breakdown)
                & report_check(
                    "invariants",
                    breakdown,
                    i.checked,
                    &i.problems,
                    &i.breakdown,
                );
            // After the reports, and whatever they found: a note about the dependency snapshot,
            // never a failure (RT-87; the module says why).
            deps_base::note(&repo::root(), breakdown);
            if !ok {
                bail!("repository checks failed");
            }
        }
        _ => unreachable!("dispatch sends only the repository checks here"),
    }
    Ok(())
}

/// Held by every test in this binary that spawns a process or takes `recipe`'s flock. A child
/// spawned while another test holds that flock inherits the descriptor until it execs, and the
/// holder's next lock then reports "held by another generator": the race `cargo_lock`'s tests note
/// (30 of 60 lib runs when they mixed). At the crate root so the generators' tests that run
/// rustfmt (`api::accounts`) take it too.
#[cfg(test)]
static SPAWN_OR_FLOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SPAWN_OR_FLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Command {
        Cli::try_parse_from(std::iter::once("xtask").chain(args.iter().copied()))
            .expect("the arguments parse")
            .command
    }

    /// Records what [`run`] asked of the world, in order, and fails where it is told to.
    #[derive(Default)]
    struct Recorded {
        root: std::path::PathBuf,
        events: Vec<String>,
        fail_dispatch: bool,
        fail_refresh: bool,
    }

    impl Effects for Recorded {
        fn root(&self) -> std::path::PathBuf {
            self.root.clone()
        }

        fn dispatch(&mut self, _: Command, _: bool) -> Result<Vec<recipe::Source>> {
            self.events.push("dispatch".to_owned());
            if self.fail_dispatch {
                bail!("the generator failed");
            }
            Ok(Vec::new())
        }

        fn refresh_lock(&mut self, root: &std::path::Path) -> Result<()> {
            self.events.push(format!("refresh {}", root.display()));
            if self.fail_refresh {
                bail!("the refresh failed");
            }
            Ok(())
        }
    }

    /// Runs `args` the way `main` does, in a directory that is not a product (so nothing is
    /// recorded), and returns the outcome and what it did.
    fn run_with(args: &[&str], mut effects: Recorded) -> (Result<()>, Vec<String>, String) {
        let root = tempfile::tempdir().expect("a temporary directory");
        let cli = Cli::try_parse_from(std::iter::once("xtask").chain(args.iter().copied()))
            .expect("the arguments parse");
        let command_line = args.iter().map(|arg| (*arg).to_owned()).collect();
        effects.root = root.path().to_path_buf();
        let outcome = run(cli, command_line, &mut effects);
        (outcome, effects.events, root.path().display().to_string())
    }

    const MANIFEST_GENERATORS: [&[&str]; 4] = [
        &["new-feature", "api", "lake"],
        &["add-database", "api"],
        &["add-auth-oidc", "api"],
        &["add-auth-accounts", "api"],
    ];

    #[test]
    fn every_generator_that_writes_a_manifest_refreshes_the_lock() {
        for args in MANIFEST_GENERATORS {
            assert!(
                edits_manifests(&command(args)),
                "{args:?} writes a Cargo.toml"
            );
            let (outcome, events, root) = run_with(args, Recorded::default());
            outcome.expect("the run succeeds");
            assert_eq!(
                events,
                ["dispatch".to_owned(), format!("refresh {root}")],
                "{args:?}: the lock of the workspace it ran in is refreshed after the generator"
            );
        }
    }

    #[test]
    fn a_failed_generator_refreshes_nothing_and_a_failed_refresh_fails_the_run() {
        let (outcome, events, _) = run_with(
            MANIFEST_GENERATORS[1],
            Recorded {
                fail_dispatch: true,
                ..Recorded::default()
            },
        );
        assert!(outcome.is_err());
        assert_eq!(events, ["dispatch"]);

        let (outcome, events, _) = run_with(
            MANIFEST_GENERATORS[1],
            Recorded {
                fail_refresh: true,
                ..Recorded::default()
            },
        );
        let error = outcome.expect_err("a lock the generator left stale is an error");
        assert!(format!("{error:#}").contains("the refresh failed"));
        assert_eq!(events.len(), 2, "{events:?}");
    }

    /// A root holding a live lock that names `app`, and a snapshot lock that seeds `boltffi`.
    fn seeded_root() -> (tempfile::TempDir, &'static str) {
        let root = tempfile::tempdir().expect("a temporary directory");
        let live = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
        let snapshot = format!(
            "{live}\n[[package]]\nname = \"boltffi\"\nversion = \"0.3.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        );
        std::fs::write(root.path().join("Cargo.lock"), live).expect("the live lock");
        let snapshot_lock = root.path().join(cargo_lock::SNAPSHOT_LOCK);
        std::fs::create_dir_all(snapshot_lock.parent().expect("a parent")).expect("deps-base");
        std::fs::write(snapshot_lock, snapshot).expect("the snapshot lock");
        (root, live)
    }

    fn lock(root: &std::path::Path) -> String {
        std::fs::read_to_string(root.join("Cargo.lock")).expect("the lock")
    }

    #[test]
    fn mains_effects_record_and_refresh_the_tree_the_generators_write() {
        // The generators find their tree with `repo::root()`; a run that recorded or refreshed
        // anywhere else would write one tree and lock another.
        assert_eq!(Real.root(), repo::root());
    }

    #[test]
    fn mains_effects_refresh_the_lock_with_cargo() {
        // A package with no dependencies, its own workspace: cargo resolves it offline with no
        // registry, no index and no network, and rewrites the seeded lock without the entry
        // nothing needs. A resolver that never runs, or always fails, leaves `boltffi` in or
        // returns an error. (Here rather than in `cargo_lock`'s tests: see the note there.)
        let _serial = serial();
        let (root, _) = seeded_root();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .expect("the manifest");
        std::fs::create_dir_all(root.path().join("src")).expect("src");
        std::fs::write(root.path().join("src/lib.rs"), "").expect("lib.rs");

        Real.refresh_lock(root.path())
            .expect("cargo resolves a dependency-free workspace offline");
        let lock = lock(root.path());
        assert!(lock.contains("name = \"app\""), "{lock}");
        assert!(
            !lock.contains("boltffi"),
            "cargo pruned the seeded entry: {lock}"
        );
    }

    #[test]
    fn a_real_refresh_cargo_cannot_resolve_reports_cargo_and_restores_the_lock() {
        // No `Cargo.toml`: cargo fails offline and online without touching a registry. The
        // message must be cargo's own (naming the manifest it was pointed at), not only the
        // refresh's frame around it, so a resolver that never reached cargo fails here.
        let _serial = serial();
        let (root, live) = seeded_root();
        let error = Real
            .refresh_lock(root.path())
            .expect_err("cargo cannot resolve a missing manifest");
        let message = format!("{error:#}");
        let manifest = root.path().join("Cargo.toml").display().to_string();
        assert!(
            message.contains("manifest path") && message.contains(&manifest),
            "{message}"
        );
        assert_eq!(lock(root.path()), live, "the seeded entry is rolled back");
    }

    #[test]
    fn a_failed_refresh_still_records_the_generator() {
        // The files are written by then, so a replay needs the step whatever the lock did.
        let _serial = serial();
        let root = tempfile::tempdir().expect("a temporary directory");
        std::fs::write(
            root.path().join("flake.nix"),
            "{ inputs.template.url = \"git+https://example.org/template\"; }\n",
        )
        .expect("flake.nix");
        xtask::recipe::create(
            root.path(),
            xtask::recipe::New {
                name: None,
                authors: "A <a@example.org>".into(),
                repository: "https://example.org".into(),
                license: "MIT".into(),
                description: "a product".into(),
                app: "counter".into(),
                org: "io.example".into(),
                drop_example: false,
                no_service: false,
            },
        )
        .expect("a recipe");
        let cli = Cli::try_parse_from(["xtask", "add-database", "api"]).expect("parses");
        let mut effects = Recorded {
            root: root.path().to_path_buf(),
            fail_refresh: true,
            ..Recorded::default()
        };
        let command_line = vec!["add-database".to_owned(), "api".to_owned()];
        let outcome = run(cli, command_line, &mut effects);
        let message = format!(
            "{:#}",
            outcome.expect_err("the refresh failure is returned")
        );
        assert!(message.contains("the refresh failed"), "{message}");
        let steps = recipe::read(root.path()).expect("the recipe").steps;
        assert_eq!(
            steps.len(),
            1,
            "the generator's step is recorded: {steps:?}"
        );
        assert_eq!(steps[0].args, ["add-database", "api"]);
    }

    #[test]
    fn source_only_generators_and_checks_leave_the_lock_alone() {
        for args in [
            &["new-migration", "api", "create_lakes"][..],
            &["new-rpc", "api", "lake", "archive-lake"],
            &["new-domain", "api", "lake", "update-lake"],
            &["check"],
        ] {
            assert!(
                !edits_manifests(&command(args)),
                "{args:?} writes no Cargo.toml"
            );
            let (outcome, events, _) = run_with(args, Recorded::default());
            outcome.expect("the run succeeds");
            assert_eq!(events, ["dispatch"], "{args:?}");
        }
    }

    #[test]
    fn the_recipe_records_web() {
        // Replay runs the recorded step again ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)): `--web` must be in it, and so must the
        // version resolved for it, which add-web mode accepts and does not use.
        let _serial = serial();
        let root = tempfile::tempdir().expect("a temporary directory");
        std::fs::write(
            root.path().join("flake.nix"),
            "{ inputs.template.url = \"git+https://example.org/template\"; }\n",
        )
        .expect("flake.nix");
        xtask::recipe::create(
            root.path(),
            xtask::recipe::New {
                name: None,
                authors: "A <a@example.org>".into(),
                repository: "https://example.org".into(),
                license: "MIT".into(),
                description: "a product".into(),
                app: "counter".into(),
                org: "io.example".into(),
                drop_example: false,
                no_service: false,
            },
        )
        .expect("a recipe");
        let args = ["add-auth-accounts", "api", "--web"];
        let cli = Cli::try_parse_from(std::iter::once("xtask").chain(args)).expect("parses");
        let Command::AddAuthAccounts { web, .. } = &cli.command else {
            panic!("add-auth-accounts parses as itself");
        };
        assert!(web, "--web reaches the generator");
        let mut effects = Recorded {
            root: root.path().to_path_buf(),
            ..Recorded::default()
        };
        run(cli, args.map(str::to_owned).to_vec(), &mut effects).expect("the run succeeds");
        let steps = recipe::read(root.path()).expect("the recipe").steps;
        assert_eq!(steps.len(), 1, "{steps:?}");
        let recorded = &steps[0].args;
        assert_eq!(
            recorded[..4],
            ["add-auth-accounts", "api", "--web", "--timestamp"]
        );
        assert_eq!(recorded.len(), 5, "{recorded:?}");
    }

    /// `check-upgrade-notes` against real history, in a tempdir repository. Here rather than in
    /// the library's tests because it spawns git, and `serial` lives in this binary.
    #[test]
    fn upgrade_notes_against_a_base_commit() {
        let _serial = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?}");
        };
        let notes = |entries: &[(&str, &str)]| {
            let mut text = "# Upgrading\n\n".to_owned();
            for (date, body) in entries {
                text.push_str(&["## ", date, " — Entry ", date, "\n\n", body, "\n\n"].concat());
            }
            std::fs::create_dir_all(root.join("docs")).expect("docs/");
            std::fs::write(root.join(upgrade_notes::PATH), text).expect("write notes");
        };
        let check = |base: &str| upgrade_notes::check_against_base(root, base, true);
        git(&["init", "--quiet"]);
        std::fs::write(root.join("README.md"), "x\n").expect("README");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "no notes yet"]);
        git(&["tag", "before-notes"]);
        notes(&[("2026-11-14", "Set a.")]);
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "notes"]);
        git(&["tag", "base"]);

        check("before-notes").expect("a base without the file is the first notes");
        check("base").expect("unchanged");
        notes(&[("2026-11-14", "Set a."), ("2026-12-01", "Set b.")]);
        check("base").expect("appended");
        notes(&[("2026-11-14", "Set A."), ("2026-12-01", "Set b.")]);
        let error = check("base").expect_err("edited");
        assert!(format!("{error:#}").contains("edited"), "{error:#}");
        notes(&[("2026-12-01", "Set b.")]);
        let error = check("base").expect_err("removed");
        assert!(format!("{error:#}").contains("removed"), "{error:#}");
        check("0000000000000000000000000000000000000000").expect("a first push");
        let error = check("no-such-ref").expect_err("an unknown base, required");
        assert!(format!("{error:#}").contains("required"), "{error:#}");
    }
}
