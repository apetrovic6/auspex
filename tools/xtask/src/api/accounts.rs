//! `cargo xtask add-auth-accounts <service>`.
//!
//! Makes one service the product's own token issuer (`docs/adr/0031`): it owns user accounts and
//! password identities, signs ES256 access tokens, publishes its keys, and keeps refresh families
//! in its database. Handlers are unchanged — they call `ctx.principal()?` and get the user's id.
//! Like `add-auth-oidc`, nothing of this exists in a product before the command runs.
//!
//! # What it writes
//!
//! - **`crates/accounts`** and, when absent, **`crates/oidc`** (whose local verifier checks this
//!   issuer's tokens), once each, from copies embedded here, with the workspace entries a product
//!   does not have between `# --- added by cargo xtask add-auth-accounts ---` markers.
//!   `the_embedded_crate_is_the_crate` keeps the copy identical to the template's crate.
//! - **`proto/auth/v1/auth.proto`**: `auth.v1.AuthService` (`RegisterAccount`, `Login`, `Refresh`,
//!   `Logout`, `VerifyEmail`, `RequestPasswordReset`, `ResetPassword`, and the protected
//!   `ChangePassword` and `SignOutEverywhere`), whose responses carry the refresh token in the body
//!   and never a cookie.
//! - **In the service:** the migration (ADR 0031's schema), `src/auth/` (the SQL store, the RPCs,
//!   the outbox sender), the `[auth]` section validated at load, the issuer's verifier in place of
//!   `identity::NoIdentities`, `GET /.well-known/jwks.json`, the `PUBLIC` and `PROTECTED` entries,
//!   and two test files: one that needs no database, one `#[ignore]`d that needs Postgres.
//!
//! - **With `--web`** (RT-64 slice 3): the issuer's own sign-in pages and ADR 0029's sealed
//!   session cookie (`src/auth/{web,pages}.rs`, the templates under `src/auth/pages/`), the `web`
//!   feature on its `accounts` dependency (the signal nix discovery reads), its `auth.*` words in
//!   `crates/i18n/locales/pages/auth/`, and two more test files. On a service that is already the
//!   issuer, `--web` installs only that ("add-web mode"); a fresh `--web` is the conversion's plan
//!   with the same edits applied, so the two trees are the same (`adding_web_later_equals_adding_it_first`).
//!
//! No entities: `src/entities/` is sea-orm-cli's, rewritten wholesale; `just
//! services/<svc>/entities` generates them from the migration when a feature wants them.
//! No key: a signing key is a deployment's secret, and a generator that wrote one would break
//! [ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)'s deterministic replay.
//!
//! # What it refuses
//!
//! A service with no database (`add-database` first), and one that verifies an outside
//! provider's tokens (`add-auth-oidc`): one service runs one mode. Both before anything is
//! written.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use super::auth::{self, WorkspaceBlock};
use super::{Service, Writes, read_for_edit, report, rustedit, write_planned};
use crate::recipe::validate_timestamp;
use crate::scaffold::Sentinels;

/// The crate's files as embedded, as `(path inside crates/accounts, contents)`.
const ACCOUNTS_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        include_str!("../../fixtures/accounts/Cargo.toml.in"),
    ),
    (
        "src/email.rs",
        include_str!("../../fixtures/accounts/src/email.rs"),
    ),
    (
        "src/lib.rs",
        include_str!("../../fixtures/accounts/src/lib.rs"),
    ),
    (
        "src/mail.rs",
        include_str!("../../fixtures/accounts/src/mail.rs"),
    ),
    (
        "src/mail/smtp.rs",
        include_str!("../../fixtures/accounts/src/mail/smtp.rs"),
    ),
    (
        "src/mail/smtp/tests.rs",
        include_str!("../../fixtures/accounts/src/mail/smtp/tests.rs"),
    ),
    (
        "src/password.rs",
        include_str!("../../fixtures/accounts/src/password.rs"),
    ),
    (
        "src/rate_limit.rs",
        include_str!("../../fixtures/accounts/src/rate_limit.rs"),
    ),
    (
        "src/rate_limit/bucket.rs",
        include_str!("../../fixtures/accounts/src/rate_limit/bucket.rs"),
    ),
    (
        "src/rate_limit/login.rs",
        include_str!("../../fixtures/accounts/src/rate_limit/login.rs"),
    ),
    (
        "src/rate_limit/tests.rs",
        include_str!("../../fixtures/accounts/src/rate_limit/tests.rs"),
    ),
    (
        "src/refresh.rs",
        include_str!("../../fixtures/accounts/src/refresh.rs"),
    ),
    (
        "src/refresh/tests.rs",
        include_str!("../../fixtures/accounts/src/refresh/tests.rs"),
    ),
    (
        "src/settings.rs",
        include_str!("../../fixtures/accounts/src/settings.rs"),
    ),
    (
        "src/signer.rs",
        include_str!("../../fixtures/accounts/src/signer.rs"),
    ),
    (
        "src/testing/mod.rs",
        include_str!("../../fixtures/accounts/src/testing/mod.rs"),
    ),
    (
        "src/testing/test-only-signing-key-a.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-signing-key-a.pem"),
    ),
    (
        "src/testing/test-only-signing-key-a.pub.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-signing-key-a.pub.pem"),
    ),
    (
        "src/testing/test-only-signing-key-b.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-signing-key-b.pem"),
    ),
    (
        "src/testing/test-only-signing-key-b.pub.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-signing-key-b.pub.pem"),
    ),
    (
        "src/testing/test-only-p384-key.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-p384-key.pem"),
    ),
    (
        "src/testing/test-only-p384-key.pub.pem",
        include_str!("../../fixtures/accounts/src/testing/test-only-p384-key.pub.pem"),
    ),
    (
        "src/web.rs",
        include_str!("../../fixtures/accounts/src/web.rs"),
    ),
    (
        "src/web/headers.rs",
        include_str!("../../fixtures/accounts/src/web/headers.rs"),
    ),
    (
        "src/web/html.rs",
        include_str!("../../fixtures/accounts/src/web/html.rs"),
    ),
    (
        "src/web/locale.rs",
        include_str!("../../fixtures/accounts/src/web/locale.rs"),
    ),
];

/// The workspace entry `crates/accounts` alone needs, kept identical to the template-only block in
/// the template's `Cargo.toml` (`the_workspace_entries_are_the_ones_the_command_writes`).
const WORKSPACE_DEPENDENCIES: &str =
    include_str!("../../fixtures/accounts/workspace-dependencies.toml");

/// Restored with the issuer, not shipped to products that never install password hashing.
const DEV_PROFILE: &str = include_str!("../../fixtures/accounts/dev-profile.toml");

/// The contract, written to `proto/auth/v1/auth.proto`.
const PROTO: &str = include_str!("../../fixtures/accounts/service/auth.proto");
/// The schema, as `src/migrations/m<timestamp>_create_accounts.rs`.
const MIGRATION: &str = include_str!("../../fixtures/accounts/service/migration.rs");
/// `src/auth/` — sentinels for the service name.
const AUTH_MOD: &str = include_str!("../../fixtures/accounts/service/auth_mod.rs");
const AUTH_STORE: &str = include_str!("../../fixtures/accounts/service/store.rs");
const AUTH_SERVICE: &str = include_str!("../../fixtures/accounts/service/service.rs");
const AUTH_MAIL: &str = include_str!("../../fixtures/accounts/service/mail.rs");
const AUTH_SWEEPER: &str = include_str!("../../fixtures/accounts/service/sweeper.rs");
/// The two test files — sentinels, plus `@PKG@`/`@CLIENT@` for the `Whoami` contract.
const TEST: &str = include_str!("../../fixtures/accounts/service/test-accounts.rs.in");
const TEST_PG: &str = concat!(
    include_str!("../../fixtures/accounts/service/test-accounts-pg.rs.in"),
    include_str!("../../fixtures/accounts/service/test-security.rs.in"),
);

/// What `--web` writes under the service's `src/auth/`, as `(path inside it, contents)`: the
/// routes, the pages and the templates a product restyles. No sentinels: they name `super::`.
const WEB_FILES: &[(&str, &str)] = &[
    ("web.rs", include_str!("../../fixtures/accounts/web/web.rs")),
    (
        "pages.rs",
        include_str!("../../fixtures/accounts/web/pages.rs"),
    ),
    (
        "pages/layout.html",
        include_str!("../../fixtures/accounts/web/pages/layout.html"),
    ),
    (
        "pages/login.html",
        include_str!("../../fixtures/accounts/web/pages/login.html"),
    ),
    (
        "pages/verify_email.html",
        include_str!("../../fixtures/accounts/web/pages/verify_email.html"),
    ),
    (
        "pages/forgot.html",
        include_str!("../../fixtures/accounts/web/pages/forgot.html"),
    ),
    (
        "pages/reset.html",
        include_str!("../../fixtures/accounts/web/pages/reset.html"),
    ),
    (
        "pages/change_password.html",
        include_str!("../../fixtures/accounts/web/pages/change_password.html"),
    ),
    (
        "pages/message.html",
        include_str!("../../fixtures/accounts/web/pages/message.html"),
    ),
    (
        "pages/auth.css",
        include_str!("../../fixtures/accounts/web/pages/auth.css"),
    ),
    (
        "pages/strip-token.js",
        include_str!("../../fixtures/accounts/web/pages/strip-token.js"),
    ),
];
/// The web routes' two test files — sentinels, plus `@PKG@`/`@CLIENT@` for `Whoami`.
const TEST_WEB: &str = include_str!("../../fixtures/accounts/web/test-accounts-web.rs.in");
const TEST_WEB_PG: &str = include_str!("../../fixtures/accounts/web/test-accounts-web-pg.rs.in");
/// The pages' words, `auth.*`, as `crates/i18n/locales/pages/auth/<locale>.toml`.
const LOCALE_EN: &str = include_str!("../../fixtures/accounts/web/locales/en.toml");
const LOCALE_HR: &str = include_str!("../../fixtures/accounts/web/locales/hr.toml");
/// The first line of a locale `--web` has no words for: English, said to be English.
const UNTRANSLATED: &str = "# untranslated: copied from en by add-auth-accounts --web\n";

/// What a web issuer's tests build their settings from, in place of the plain issuer's: the same,
/// with the test cookie key, which `Accounts::new` requires once the routes need it.
const PLAIN_TEST_SETTINGS: &str = "accounts::testing::settings()";
const WEB_TEST_SETTINGS: &str = "accounts::testing::web_settings()";

/// The `AuthService` methods `tests/<name>/auth.rs` classifies public (ADR 0031 — nobody signing
/// in has an access token, `Logout` must outlive one, and whoever forgot their password has none).
const PUBLIC_METHODS: &[&str] = &[
    "auth.v1.AuthService/Login",
    "auth.v1.AuthService/Logout",
    "auth.v1.AuthService/Refresh",
    "auth.v1.AuthService/RegisterAccount",
    "auth.v1.AuthService/RequestPasswordReset",
    "auth.v1.AuthService/ResetPassword",
    "auth.v1.AuthService/VerifyEmail",
];

/// The `AuthService` methods that act on the signed-in account, and so need its access token:
/// classified `PROTECTED`, which makes the converted service's own suite call each one
/// anonymously and expect `unauthenticated`.
const PROTECTED_METHODS: &[&str] = &[
    "auth.v1.AuthService/ChangePassword",
    "auth.v1.AuthService/SignOutEverywhere",
];

/// Make `name` the product's token issuer, and with `web` give it its own sign-in pages.
///
/// With `web` on a service that is already the issuer (without them), installs only the web part:
/// a recorded `add-auth-accounts <svc>` followed by `add-auth-accounts <svc> --web` writes the
/// same tree as one `add-auth-accounts <svc> --web` (`adding_web_later_equals_adding_it_first`).
///
/// # Errors
///
/// Returns an error if the service has no database, already has authentication (or, with `web`,
/// already serves the web routes, or has half of them), if a file it would write exists, if an
/// anchored edit does not match, or if the repository lacks something the crates need — all
/// before anything is written.
pub fn add_auth_accounts(name: &str, timestamp: &str, web: bool) -> Result<()> {
    let service = Service::open(name)?;
    let outcome = generate(&service, timestamp, web)?;

    for (written, crate_dir) in [
        (outcome.crates.accounts, "crates/accounts"),
        (outcome.crates.oidc, "crates/oidc"),
    ] {
        if written {
            println!("\n  {crate_dir} was not in this repository; it is now.");
        }
    }

    if outcome.converted {
        println!("\n  Before the first deploy, a deployment must set (docs/adr/0031):");
        println!(
            "    APP__AUTH__PUBLIC_URL               the public https origin: every token's `iss`"
        );
        println!(
            "    APP__AUTH__ISSUER__SIGNING_KEY_FILE a PKCS#8 PEM P-256 private key, made with"
        );
        println!("        openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256");
        println!("  The service refuses to start without either, naming it. Never commit the key.");
        println!("\n  Configure [auth.email] transport = smtp, from and SMTP host/port/TLS.");
        println!(
            "  Mount credentials and set APP__AUTH__EMAIL__SMTP__PASSWORD_FILE (services/README.md)."
        );
        println!(
            "  Log transport requires explicit local/test APP_PROFILE and a loopback public URL."
        );
    }
    if outcome.web {
        print_web_upgrade_note();
    }
    println!("\nNext:");
    if outcome.converted {
        println!("  just proto::generate            # auth.v1.AuthService is codegen input");
    }
    for locale in &outcome.untranslated {
        println!(
            "  translate crates/i18n/locales/pages/auth/{locale}.toml  # an untranslated copy of en"
        );
    }
    println!("  cargo test -p {}", service.name);
    println!(
        "  ACCOUNTS_TEST_DATABASE_URL=postgres://… cargo test -p {} -- --ignored",
        service.name
    );
    println!("  # the flows that write rows, against a database the tests may write to");
    Ok(())
}

/// What a deployment must change before it runs the web pages ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)'s upgrade note; ADR
/// 0031's slice 3b and 3c amendments say the same).
fn print_web_upgrade_note() {
    println!("\n  Before deploying the web pages, a deployment must also set (docs/adr/0031):");
    println!("    APP__AUTH__COOKIE_KEY_FILE  a file holding the session cookie's key, made with");
    println!("        openssl rand -base64 32");
    println!("  The service refuses to start without it, naming auth.cookie_key. Never commit it.");
    println!(
        "  APP__AUTH__PUBLIC_URL must be the origin BROWSERS use: the CSRF check compares their"
    );
    println!(
        "  `Origin` with it (in development behind Trunk, Trunk's origin, not this service's)."
    );
    println!(
        "  A web shell links /auth/login and, in development, proxies /auth to this service (the"
    );
    println!(
        "  counter shell's Trunk.toml has the `/auth` [[proxy]], with no_redirect, that does it)."
    );
    println!(
        "  Drop query strings under /auth/ from proxy access logs: a mail link's token is in one."
    );
    println!(
        "  Every link a mail carries lands on a page here: /auth/verify-email, /auth/password/reset"
    );
    println!(
        "  and /auth/password/forgot. A signed-in user changes a password at /auth/password/change;"
    );
    println!("  link it from the product's own account page.");
}

/// Which shared crates a run wrote, because the repository did not have them.
#[derive(Debug, Default, Clone, Copy)]
struct Crates {
    accounts: bool,
    oidc: bool,
}

/// What a run did, so the reporting can stay outside it.
#[derive(Debug)]
pub(super) struct Outcome {
    written: Vec<PathBuf>,
    amended: Vec<PathBuf>,
    crates: Crates,
    /// The service became the issuer in this run.
    converted: bool,
    /// The web part was installed in this run.
    web: bool,
    /// The product's locales the pages had no words for, given an English copy.
    untranslated: Vec<String>,
}

/// Everything a run writes, resolved before anything is.
///
/// A fresh `--web` is the conversion's plan with [`add_web`] applied to its texts, and adding the
/// web later is [`add_web`] applied to the same files as the conversion left them: one function
/// over the same texts, which is what makes the two trees the same.
#[derive(Debug, Default)]
struct Plan {
    /// Files that do not exist yet.
    writes: Vec<(PathBuf, String)>,
    /// Files that exist, rewired.
    edits: Vec<(PathBuf, String)>,
    crates: Crates,
    converted: bool,
    web: bool,
    untranslated: Vec<String>,
}

impl Plan {
    /// Apply `edit` to `path`'s planned text: a file this plan writes or already rewires, or,
    /// the first time it is named, the file on disk.
    fn edit(
        &mut self,
        service: &Service,
        path: &Path,
        edit: &dyn Fn(&str) -> Result<String>,
    ) -> Result<()> {
        let rewire =
            |text: &str| edit(text).with_context(|| format!("editing {}", service.rel(path)));
        if let Some((_, text)) = self
            .writes
            .iter_mut()
            .chain(self.edits.iter_mut())
            .find(|(planned, _)| planned == path)
        {
            *text = rewire(text)?;
            return Ok(());
        }
        let text = rewire(&read_for_edit(service, path)?)?;
        self.edits.push((path.to_path_buf(), text));
        Ok(())
    }

    fn write(&mut self, path: PathBuf, contents: String) {
        self.writes.push((path, contents));
    }

    /// Write it all: the new files first, refused as a set if any exists, then the edits.
    fn commit(self, service: &Service) -> Result<Outcome> {
        let mut writes = Writes::default();
        for (path, contents) in self.writes {
            writes.add(path, contents);
        }
        let amended = self.edits.iter().map(|(path, _)| path.clone()).collect();
        let written = writes.commit(service)?;
        write_planned(service, &self.edits)?;
        Ok(Outcome {
            written,
            amended,
            crates: self.crates,
            converted: self.converted,
            web: self.web,
            untranslated: self.untranslated,
        })
    }
}

/// Plan, write, format and list a run: the whole command but its notes.
///
/// # Errors
///
/// Same as [`add_auth_accounts`].
pub(super) fn generate(service: &Service, timestamp: &str, web: bool) -> Result<Outcome> {
    let outcome = plan(service, timestamp, web)?.commit(service)?;
    let amended: Vec<&Path> = outcome.amended.iter().map(PathBuf::as_path).collect();
    report(service, &outcome.written, &amended)?;
    Ok(outcome)
}

/// The conversion, written but neither formatted nor reported: the half a test can drive.
///
/// # Errors
///
/// Same as [`add_auth_accounts`] without `web`.
#[cfg(test)]
pub(super) fn convert(service: &Service, timestamp: &str) -> Result<Outcome> {
    plan(service, timestamp, false)?.commit(service)
}

/// Which shape of issuer a service is, read from its manifest the way nix discovery reads it:
/// the production `accounts` dependency makes it an issuer, and that dependency's `web` feature
/// one that serves its own pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Not an issuer (yet).
    Plain,
    Issuer,
    WebIssuer,
}

fn shape(service: &Service, manifest: &str) -> Result<Shape> {
    let path = service.dir.join("Cargo.toml");
    let document: toml_edit::DocumentMut = manifest
        .parse()
        .with_context(|| format!("{} does not parse as TOML", service.rel(&path)))?;
    let Some(accounts) = document
        .get("dependencies")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("accounts"))
    else {
        return Ok(Shape::Plain);
    };
    let feature = accounts
        .get("features")
        .and_then(toml_edit::Item::as_array)
        .is_some_and(|features| features.iter().any(|f| f.as_str() == Some("web")));
    let routes = service.src("auth/web.rs");
    match (feature, routes.is_file()) {
        (false, false) => Ok(Shape::Issuer),
        (true, true) => Ok(Shape::WebIssuer),
        (feature, _) => bail!(
            "service {:?} is half a web issuer: the `accounts` dependency in {} {} the `web` \
             feature, but {} is {}. This command installs one shape and does not repair another: \
             restore both halves, or neither, by hand",
            service.name,
            service.rel(&path),
            if feature { "has" } else { "lacks" },
            service.rel(&routes),
            if feature { "missing" } else { "there" },
        ),
    }
}

/// Every refusal, then the whole plan, for `web` or not.
fn plan(service: &Service, timestamp: &str, web: bool) -> Result<Plan> {
    // The version names the migration file, so a replay must be handed the one recorded. In
    // add-web mode no migration is written, and the recorded version is accepted and unused.
    validate_timestamp(timestamp)?;
    let manifest = read_for_edit(service, &service.dir.join("Cargo.toml"))?;
    match (shape(service, &manifest)?, web) {
        (Shape::Plain, false) => convert_plan(service, timestamp),
        (Shape::Plain, true) => {
            let mut plan = convert_plan(service, timestamp)?;
            add_web(service, &mut plan)?;
            Ok(plan)
        }
        (Shape::Issuer, true) => {
            let mut plan = Plan::default();
            add_web(service, &mut plan)?;
            Ok(plan)
        }
        (Shape::WebIssuer, true) => bail!(
            "service {:?} already serves the web routes — {} exists and its `accounts` dependency \
             has the `web` feature. Nothing to do",
            service.name,
            service.rel(&service.src("auth/web.rs"))
        ),
        (Shape::Issuer | Shape::WebIssuer, false) => Err(already_the_issuer(service)),
    }
}

/// The conversion's plan: what makes the service the issuer.
fn convert_plan(service: &Service, timestamp: &str) -> Result<Plan> {
    let config = service.src("config.rs");
    let manifest = service.dir.join("Cargo.toml");
    let tests = service.dir.join(format!("tests/{}", service.name));
    let proto = service.root.join("proto/auth/v1/auth.proto");

    // Every refusal first, with its reason.
    service.require_database().context(
        "add-auth-accounts keeps accounts and refresh families in the service's database",
    )?;
    let config_text = read_for_edit(service, &config)?;
    let manifest_text = read_for_edit(service, &manifest)?;
    refuse_if_installed(service, &config_text, &manifest_text)?;
    if proto.exists() {
        bail!(
            "{} already exists — another service in this product already issues tokens, or the \
             contract was written by hand. One issuer per product: its `auth.v1` package is the \
             product's sign-in contract",
            service.rel(&proto)
        );
    }
    let contract = auth::contract(service)?;

    let accounts_dir = service.root.join("crates/accounts");
    let oidc_dir = service.root.join("crates/oidc");
    let accounts_present = accounts_dir.join("Cargo.toml").is_file();
    let oidc_present = oidc_dir.join("Cargo.toml").is_file();
    let root_manifest = plan_workspace(service, oidc_present, accounts_present)?;

    let sentinels = Sentinels::new(&service.name);
    let mut plan = Plan {
        crates: Crates {
            accounts: !accounts_present,
            oidc: !oidc_present,
        },
        converted: true,
        ..Plan::default()
    };
    if !accounts_present {
        for (path, contents) in ACCOUNTS_FILES {
            plan.write(accounts_dir.join(path), (*contents).to_owned());
        }
    }
    if !oidc_present {
        for (path, contents) in auth::OIDC_FILES {
            plan.write(oidc_dir.join(path), (*contents).to_owned());
        }
    }
    let migration = format!("m{timestamp}_create_accounts");
    plan.write(proto, PROTO.to_owned());
    plan.write(
        service.src(&format!("migrations/{migration}.rs")),
        MIGRATION.to_owned(),
    );
    plan.write(service.src("auth/mod.rs"), sentinels.apply(AUTH_MOD));
    plan.write(service.src("auth/store.rs"), sentinels.apply(AUTH_STORE));
    plan.write(
        service.src("auth/service.rs"),
        sentinels.apply(AUTH_SERVICE),
    );
    plan.write(service.src("auth/mail.rs"), sentinels.apply(AUTH_MAIL));
    plan.write(
        service.src("auth/sweeper.rs"),
        sentinels.apply(AUTH_SWEEPER),
    );
    let contracted = |text: &str| {
        sentinels
            .apply(text)
            .replace("@PKG@", &contract.package)
            .replace("@CLIENT@", &contract.client)
    };
    plan.write(tests.join("accounts.rs"), contracted(TEST));
    plan.write(tests.join("accounts_pg.rs"), contracted(TEST_PG));

    plan.edits = plan_edits(service, &config_text, &manifest_text, &migration)?;
    if let Some(text) = root_manifest {
        plan.edits.push((service.root.join("Cargo.toml"), text));
    }
    Ok(plan)
}

/// The web part, on `plan`'s texts: the conversion's, or, on an issuer without it, the files on
/// disk. Every edit here must find its anchor in both, formatted or not.
fn add_web(service: &Service, plan: &mut Plan) -> Result<()> {
    let tests = service.dir.join(format!("tests/{}", service.name));
    let i18n = service.root.join("crates/i18n");
    if !i18n.join("Cargo.toml").is_file() {
        bail!(
            "--web words its pages through crates/i18n, which this repository does not have \
             (the template ships it): restore it, or run add-auth-accounts without --web"
        );
    }
    let locales = i18n.join("locales/pages/auth");
    if locales.exists() {
        bail!(
            "{} already exists — the sign-in pages' `auth.*` namespace would be another's. \
             Rename that namespace first",
            service.rel(&locales)
        );
    }
    let contract = auth::contract(service)?;
    let sentinels = Sentinels::new(&service.name);

    plan.edit(service, &service.dir.join("Cargo.toml"), &web_manifest)?;
    plan.edit(service, &service.src("auth/mod.rs"), &web_auth_mod)?;
    plan.edit(service, &service.src("config.rs"), &web_config)?;
    plan.edit(service, &service.src("startup.rs"), &web_startup)?;
    plan.edit(
        service,
        &service.dir.join(format!("config/{}.toml", service.name)),
        &web_settings_toml,
    )?;
    plan.edit(service, &tests.join("main.rs"), &|text| {
        rustedit::insert_mod(text, "mod accounts_web;", "mod auth;")
    })?;
    plan.edit(service, &tests.join("helpers.rs"), &web_test_settings)?;
    plan.edit(service, &tests.join("accounts.rs"), &web_accounts_test)?;
    plan.edit(
        service,
        &tests.join("accounts_pg.rs"),
        &web_accounts_pg_test,
    )?;

    for (path, contents) in WEB_FILES {
        plan.write(service.src(&format!("auth/{path}")), (*contents).to_owned());
    }
    let contracted = |text: &str| {
        sentinels
            .apply(text)
            .replace("@PKG@", &contract.package)
            .replace("@CLIENT@", &contract.client)
    };
    plan.write(tests.join("accounts_web.rs"), contracted(TEST_WEB));
    plan.write(tests.join("accounts_web_pg.rs"), contracted(TEST_WEB_PG));

    // One file per locale the product has, so `locale_files_are_complete` and i18n's coverage
    // test stay green: words for English and Croatian, and for any other an English copy that
    // says so, named in the "Next" output (design Q2).
    for locale in product_locales(&i18n.join("locales"))? {
        let contents = match locale.as_str() {
            "en" => LOCALE_EN.to_owned(),
            "hr" => LOCALE_HR.to_owned(),
            _ => {
                plan.untranslated.push(locale.clone());
                format!("{UNTRANSLATED}{LOCALE_EN}")
            }
        };
        plan.write(locales.join(format!("{locale}.toml")), contents);
    }
    plan.web = true;
    Ok(())
}

/// Every locale code in `crates/i18n/locales/**`, sorted: the union is the locale set, as the
/// `locale_files_are_complete` invariant reads it. English is always one, being the fallback.
fn product_locales(dir: &Path) -> Result<Vec<String>> {
    let mut found = std::collections::BTreeSet::from(["en".to_owned()]);
    let mut walk = vec![dir.to_path_buf()];
    while let Some(dir) = walk.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
        {
            let path = entry?.path();
            if path.is_dir() {
                walk.push(path);
            } else if path.extension().is_some_and(|ext| ext == "toml")
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            {
                found.insert(stem.to_owned());
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// Every edit to a file the service already has, resolved before anything is written.
fn plan_edits(
    service: &Service,
    config_text: &str,
    manifest_text: &str,
    migration: &str,
) -> Result<Vec<(PathBuf, String)>> {
    let snake = service.name.replace('-', "_");
    let tests = service.dir.join(format!("tests/{}", service.name));
    let plan =
        |path: PathBuf, edit: &dyn Fn(&str) -> Result<String>| -> Result<(PathBuf, String)> {
            let text = read_for_edit(service, &path)?;
            let edited = edit(&text).with_context(|| format!("editing {}", service.rel(&path)))?;
            Ok((path, edited))
        };
    Ok(vec![
        plan(service.src("lib.rs"), &|text| {
            rustedit::insert_mod(text, "pub mod auth;", "pub mod config;")
        })?,
        plan(service.src("migrations/mod.rs"), &|text| {
            let text = rustedit::insert_mod(text, &format!("mod {migration};"), "pub mod adopt;")?;
            rustedit::push_migration(&text, migration)
        })?,
        plan(service.src("config.rs"), &|_| plan_config(config_text))?,
        plan(service.src("main.rs"), &|text| plan_main(text, &snake))?,
        plan(service.src("startup.rs"), &plan_startup)?,
        plan(service.dir.join("Cargo.toml"), &|_| {
            plan_manifest(manifest_text)
        })?,
        plan(
            service.dir.join(format!("config/{}.toml", service.name)),
            &plan_settings_toml,
        )?,
        plan(tests.join("main.rs"), &|text| {
            let text = rustedit::insert_mod(text, "mod accounts;", "mod auth;")?;
            rustedit::insert_mod(&text, "mod accounts_pg;", "mod auth;")
        })?,
        plan(tests.join("helpers.rs"), &|text| plan_helpers(text, &snake))?,
        plan(service.auth_test(), &plan_auth_test)?,
    ])
}

/// The refusal for a second conversion.
fn already_the_issuer(service: &Service) -> anyhow::Error {
    anyhow::anyhow!(
        "service {:?} is already its own token issuer — {} depends on `accounts`. Nothing to \
         do; this command installs one shape and does not repair another (`--web` adds the web \
         pages to an issuer that has none)",
        service.name,
        service.rel(&service.dir.join("Cargo.toml"))
    )
}

/// Refuse a service that already has authentication, naming which.
fn refuse_if_installed(service: &Service, config: &str, manifest: &str) -> Result<()> {
    let document: toml_edit::DocumentMut = manifest.parse().with_context(|| {
        format!(
            "{} does not parse as TOML",
            service.rel(&service.dir.join("Cargo.toml"))
        )
    })?;
    let depends = |name: &str| {
        document
            .get("dependencies")
            .and_then(toml_edit::Item::as_table_like)
            .is_some_and(|table| table.contains_key(name))
    };
    if depends("accounts") {
        return Err(already_the_issuer(service));
    }
    if depends("oidc") || config.contains("AuthSettings") {
        bail!(
            "service {:?} already verifies an outside OIDC provider's tokens \
             (`cargo xtask add-auth-oidc`), so it cannot also issue its own: one service runs one \
             mode (docs/adr/0031). A handler would get subjects from two namespaces. Make a \
             different service the issuer",
            service.name
        );
    }
    Ok(())
}

/// The workspace entries the crates being written need, planned in sequence on one text.
fn plan_workspace(
    service: &Service,
    oidc_present: bool,
    accounts_present: bool,
) -> Result<Option<String>> {
    // Even an existing issuer crate may predate the dev-profile optimization.
    let path = service.root.join("Cargo.toml");
    let original = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "reading {} for its workspace dependencies",
            service.rel(&path)
        )
    })?;
    let mut text = original.clone();
    if !oidc_present {
        let block = auth::oidc_workspace_block("add-auth-accounts")?;
        if let Some(planned) = auth::plan_workspace_text(service, &text, &block)? {
            text = planned;
        }
    }
    if !accounts_present {
        let block = WorkspaceBlock {
            crate_dir: "crates/accounts",
            member_glob: Some("crates/*"),
            needs: auth::inherited_dependencies(manifest_of(ACCOUNTS_FILES)?)?,
            // Include `auth`'s blocks as fallback so an existing pre-`base64` `crates/oidc`
            // upgrades cleanly: `plan_workspace_text` emits only entries in `needs`, so no
            // uninherited HTTPS crate can leak in.
            provided: &[
                WORKSPACE_DEPENDENCIES,
                auth::SHARED_HTTPS_DEPENDENCIES,
                auth::WORKSPACE_DEPENDENCIES,
            ],
            command: "add-auth-accounts",
        };
        if let Some(planned) = auth::plan_workspace_text(service, &text, &block)? {
            text = planned;
        }
    }
    // The service's own `base64.workspace = true` dev-dependency (`plan_manifest`). Restored above
    // with `crates/accounts`, which inherits it too; checked again because an existing crate skips
    // that block, and a workspace without the entry would fail to load at the first build.
    let service_dir = format!("services/{}", service.name);
    let block = WorkspaceBlock {
        crate_dir: &service_dir,
        member_glob: None,
        needs: vec!["base64".to_owned()],
        provided: &[auth::SHARED_HTTPS_DEPENDENCIES],
        command: "add-auth-accounts",
    };
    if let Some(planned) = auth::plan_workspace_text(service, &text, &block)? {
        text = planned;
    }
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .context("parsing Cargo.toml for the password dev profile")?;
    let wanted = DEV_PROFILE
        .parse::<toml_edit::DocumentMut>()
        .context("parsing the embedded password dev profile")?;
    let packages = wanted["profile"]["dev"]["package"]
        .as_table()
        .context("the embedded password dev profile has no packages")?;
    for (name, value) in packages {
        // A product's explicit choice wins; adding another issuer must not reset it.
        if document
            .get("profile")
            .and_then(|profile| profile.get("dev"))
            .and_then(|dev| dev.get("package"))
            .and_then(|packages| packages.get(name))
            .is_none()
        {
            document["profile"]["dev"]["package"][name] = value.clone();
        }
    }
    text = document.to_string();
    Ok((text != original).then_some(text))
}

fn manifest_of(files: &[(&'static str, &'static str)]) -> Result<&'static str> {
    files
        .iter()
        .find_map(|(path, contents)| (*path == "Cargo.toml").then_some(*contents))
        .context("the embedded crate has no manifest")
}

// -------------------------------------------------------------------------------------------------
// The edits
// -------------------------------------------------------------------------------------------------

/// `src/config.rs`: the `[auth]` section, validated at load beside the database.
fn plan_config(source: &str) -> Result<String> {
    rustedit::apply(
        source,
        &[
            rustedit::Edit {
                what: "add `auth` to Settings",
                find: "    pub application: ApplicationSettings,",
                replace: "    pub application: ApplicationSettings,\n    \
                    /// This service as the product's own token issuer (`docs/adr/0031`), written by\n    \
                    /// `cargo xtask add-auth-accounts`. Absent is refused at load, by name.\n    \
                    #[serde(default)]\n    \
                    pub auth: accounts::AuthSettings,"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "validate the auth section beside the database one",
                find: "    settings.database.validate()?;",
                replace: "    settings.database.validate()?;\n    \
                    // Before sockets open: no public URL or signing key stops the service by name,\n    \
                    // rather than starting it to refuse every sign-in.\n    \
                    settings.auth.validate(std::env::var(settings::PROFILE_VAR).ok().as_deref())?;\n    \
                    // Build the selected transport before sockets open; logging also requires\n    \
                    // a loopback public URL.\n    \
                    crate::auth::mail::configured_mailer(&settings.auth)?;"
                    .to_owned(),
            },
        ],
    )
}

/// `src/main.rs`: the issuer's verifier where `identity::NoIdentities` was, and the mail sender.
fn plan_main(source: &str, snake: &str) -> Result<String> {
    rustedit::apply(
        source,
        &[
            rustedit::Edit {
                what: "replace the shipped verifier with the issuer's own",
                find: "            let verifier = Arc::new(identity::NoIdentities);",
                replace: format!(
                    "            // Installed by `cargo xtask add-auth-accounts` (`docs/adr/0031`) in place of\n\
                     \x20           // `identity::NoIdentities`, so the comment above is the history of this line.\n\
                     \x20           // This service is its own issuer: `Accounts` holds the signing key the RPCs\n\
                     \x20           // mint with, and its verifier checks those tokens against the service's own\n\
                     \x20           // public keys, with no network. `config::load` already refused a missing key.\n\
                     \x20           let accounts = {snake}::auth::Accounts::new(&settings.auth)\n\
                     \x20               .context(\"could not build the token issuer\")?;\n\
                     \x20           let verifier = accounts.verifier();\n\
                     \x20           // The dummy hash an unknown address is checked against, made now, so the first\n\
                     \x20           // such sign-in costs what every later one does.\n\
                     \x20           accounts::password::warm()\n\
                     \x20               .await\n\
                     \x20               .context(\"could not prepare password verification\")?;\n\
                     \x20           // The outbox sender uses the explicitly configured transport.\n\
                     \x20           let mailer = {snake}::auth::mail::configured_mailer(&settings.auth)\n\
                     \x20               .context(\"no mail transport for this deployment\")?;\n\
                     \x20           {snake}::auth::mail::spawn_sender(db.clone(), accounts.clone(), mailer);\n\
                     \x20           // Deletes expired tokens on a timer (ADR 0031).\n\
                     \x20           {snake}::auth::sweeper::spawn_sweeper(db.clone(), accounts.clone());",
                ),
            },
            rustedit::Edit {
                what: "hand the issuer to the application",
                find: "App::build(&settings, db, verifier)",
                replace: "App::build(&settings, db, accounts, verifier)".to_owned(),
            },
            rustedit::Edit {
                what: "drop the `Arc` import the verifier no longer needs",
                find: "use std::sync::Arc;\n\n",
                replace: String::new(),
            },
        ],
    )
}

/// `src/startup.rs`: thread `Accounts` through, mount the JWKS, register the service.
fn plan_startup(source: &str) -> Result<String> {
    let source = source.replace(
        "    // Threaded in for the features that need one. Until the first does, nothing\n\
         \x20   // reads it — the binding keeps the signature stable so adding a\n\
         \x20   // database-backed feature is a line here rather than a change through three\n\
         \x20   // functions. `cargo xtask new-feature` removes this when it adds that line.\n\
         \x20   let _ = &db;\n\n",
        "",
    );
    let source = rustedit::apply(
        &source,
        &[
            rustedit::Edit {
                what: "attach the socket peer for authentication budgets",
                find: "axum::serve(self.listener, self.router)",
                replace: "axum::serve(self.listener, self.router.into_make_service_with_connect_info::<std::net::SocketAddr>())".to_owned(),
            },
            rustedit::Edit {
                what: "take the issuer in App::build",
                find: "        db: DatabaseConnection,\n        verifier: Arc<dyn VerifyCredential>,\n    ) -> std::io::Result<Self> {",
                replace: "        db: DatabaseConnection,\n        accounts: crate::auth::Accounts,\n        verifier: Arc<dyn VerifyCredential>,\n    ) -> std::io::Result<Self> {".to_owned(),
            },
            rustedit::Edit {
                what: "pass the issuer to build_router",
                find: "            router: build_router(\n                db,\n                verifier,",
                replace: "            router: build_router(\n                db,\n                accounts,\n                verifier,".to_owned(),
            },
            rustedit::Edit {
                what: "take the issuer in build_router",
                find: "pub fn build_router(\n    db: DatabaseConnection,\n    verifier: Arc<dyn VerifyCredential>,",
                replace: "pub fn build_router(\n    db: DatabaseConnection,\n    accounts: crate::auth::Accounts,\n    verifier: Arc<dyn VerifyCredential>,".to_owned(),
            },
            rustedit::Edit {
                what: "take the issuer in register_services",
                find: "pub fn register_services(router: Router, db: DatabaseConnection) -> Router {",
                replace: "pub fn register_services(\n    router: Router,\n    db: DatabaseConnection,\n    accounts: crate::auth::Accounts,\n) -> Router {".to_owned(),
            },
        ],
    )?;
    let source = pass_to_register_services(&source)?;
    let source = mount_jwks(&source)?;
    rustedit::register_service(&source, "accounts.service(db)")
}

/// Pass the issuer to `register_services`, whichever of the two shapes the call has: the
/// scaffolded one moves `db`, `services/api` clones it because its probes take the pool too.
fn pass_to_register_services(source: &str) -> Result<String> {
    for db in ["db", "db.clone()"] {
        let find = format!("let registered = register_services(Router::new(), {db});");
        if source.contains(&find) {
            return Ok(source.replacen(
                &find,
                &format!(
                    "let jwks = accounts.routes();\n    \
                     let registered = register_services(Router::new(), {db}, accounts);"
                ),
                1,
            ));
        }
    }
    bail!(
        "no `let registered = register_services(Router::new(), db);` (or `db.clone()`) to pass \
         the issuer to"
    )
}

/// Mount `/.well-known/jwks.json` beside the probes: after the `.merge(health::http::probes(..))`
/// call, whatever the probes take (nothing in a scaffolded service, the pool in `services/api`).
fn mount_jwks(source: &str) -> Result<String> {
    let start = source.find(".merge(health::http::probes(").ok_or_else(|| {
        anyhow::anyhow!("no `.merge(health::http::probes(..))` to mount the JWKS beside")
    })?;
    // The `.merge(`'s own closing parenthesis, matched by depth: the first `);` after it would
    // be some later statement's if the probes are not the last call of the chain.
    let open = start + ".merge".len();
    let mut depth = 0_usize;
    let mut close = None;
    for (offset, ch) in source[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + offset + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close.ok_or_else(|| anyhow::anyhow!("the probes' `.merge(` is never closed"))?;
    Ok(format!(
        "{}\n        \
         // `/.well-known/jwks.json`: the issuer's public keys, at the root like the\n        \
         // probes, because a well-known URI is not under the API prefix.\n        \
         .merge(jwks){}",
        &source[..close],
        &source[close..]
    ))
}

/// `Cargo.toml`: the crate, and what the generated store and tests name.
fn plan_manifest(source: &str) -> Result<String> {
    let mut document: toml_edit::DocumentMut = source.parse()?;
    let dependencies = document
        .get_mut("dependencies")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("the manifest has no [dependencies] table"))?;
    let mut path = toml_edit::InlineTable::new();
    path.insert("path", "../../crates/accounts".into());
    dependencies.insert(
        "accounts",
        toml_edit::Item::Value(toml_edit::Value::InlineTable(path)),
    );
    if let Some(mut key) = dependencies.key_mut("accounts") {
        key.leaf_decor_mut().set_prefix(
            "# This service as its own token issuer; wired in `main.rs` (docs/adr/0031).\n",
        );
    }
    for (name, spec) in [
        (
            "chrono",
            r#"{ version = "0.4", default-features = false, features = ["clock", "std"] }"#,
        ),
        ("uuid", r#"{ version = "1", features = ["v4", "v7"] }"#),
        ("serde_json", r#""1""#),
    ] {
        if !dependencies.contains_key(name) {
            let value: toml_edit::Value = spec.parse()?;
            dependencies.insert(name, toml_edit::Item::Value(value));
        }
    }

    if document.get("dev-dependencies").is_none() {
        document["dev-dependencies"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let dev = document
        .get_mut("dev-dependencies")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("[dev-dependencies] is not a table"))?;
    let mut testing = toml_edit::InlineTable::new();
    testing.insert("path", "../../crates/accounts".into());
    let mut features = toml_edit::Array::new();
    features.push("testing");
    testing.insert("features", toml_edit::Value::Array(features));
    dev.insert(
        "accounts",
        toml_edit::Item::Value(toml_edit::Value::InlineTable(testing)),
    );
    if let Some(mut key) = dev.key_mut("accounts") {
        key.leaf_decor_mut().set_prefix(
            "# A store in memory and the PUBLIC test-only signing keys (`accounts::testing`).\n\
             # Dev-only: no binary carries them.\n",
        );
    }
    // The SMTP roundtrip reads wire DATA, not a pre-encoding Message body. `base64` inherits the
    // workspace entry (`plan_workspace` makes sure there is one): a version here was a second place
    // to bump, and its default features turned `simd-unsafe` back on for the tests.
    if !dev.contains_key("base64") {
        let mut entry = toml_edit::Table::new();
        entry.set_dotted(true);
        entry.insert("workspace", toml_edit::value(true));
        dev.insert("base64", toml_edit::Item::Table(entry));
    }
    if !dev.contains_key("quoted_printable") {
        dev.insert("quoted_printable", toml_edit::value("0.5"));
    }
    Ok(document.to_string())
}

/// `config/<name>.toml`: the `[auth]` section, with the one choice written out.
fn plan_settings_toml(source: &str) -> Result<String> {
    auth::refuse_existing_auth_table(source)?;
    Ok(format!(
        "{}\n\n[auth]\n\
         # This service is the product's own token issuer (docs/adr/0031).\n\
         # Unknown [auth] keys/tables and [auth.rate_limit] keys are refused.\n\
         #\n\
         # Whether a password account must confirm its address before it gets a session. Written\n\
         # out although it is the default, so the choice is visible: `false` brings back address\n\
         # enumeration through registration, and lets an account registered with someone else's\n\
         # address be used by whoever registered it until the owner arrives.\n\
         require_email_verification = true\n\
         #\n\
         # Lifetimes in seconds. The access TTL is also how long a revoked session keeps working.\n\
         # access_token_ttl_seconds = 900\n\
         # refresh_token_ttl_seconds = 2592000\n\
         # refresh_grace_seconds = 10\n\
         # How long a password reset link works, from when it is mailed: 300..=3600.\n\
         # reset_token_ttl_seconds = 1800\n\
         # Expired refresh and one-time tokens are deleted by a periodic task. The defaults suit\n\
         # a product; [auth.sweeper] interval_seconds = 3600 (60..=86400), retention_seconds =\n\
         # 604800 (86400..=31536000, kept after expiry), batch_size = 1000 (100..=10000).\n\
         #\n\
         # Not here, deliberately — each names a deployment, and this file is baked into the image:\n\
         #   public_url   the public https origin, every token's `iss`: APP__AUTH__PUBLIC_URL\n\
         #   audience     defaults to public_url\n\
         #   [auth.issuer] signing_key: a PKCS#8 PEM P-256 private key, a secret, through\n\
         #     APP__AUTH__ISSUER__SIGNING_KEY_FILE. Generate with\n\
         #     openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256\n\
         #   [auth.issuer] published_keys: public PEMs still accepted during a key rotation\n\
         \n[auth.email]\n\
         # Local launcher only: deployment must select smtp and supply from, plus\n\
         # [auth.email.smtp] host, port, tls = \"starttls\" or \"implicit\".\n\
         # Pair username with password via APP__AUTH__EMAIL__SMTP__PASSWORD_FILE; never commit it.\n\
         # Optional public CA: APP__AUTH__EMAIL__SMTP__CA_PEM_FILE (PEM contents, not a path key).\n\
         # The module's credentials.APP__AUTH__EMAIL__SMTP__PASSWORD / CA_PEM use LoadCredential,\n\
         # readable with DynamicUser. _FILE reads are regular files only, capped at 1 MiB.\n\
         # timeout_seconds defaults to 30 (1..=300): TCP connect plus deadline through DATA.\n\
         # QUIT cleanup is separately bounded and cannot turn accepted DATA into failure.\n\
         # Unicode local parts require SMTPUTF8. Plaintext none requires local/test + loopback host.\n\
         transport = \"log\"\n\
         \n[auth.rate_limit]\n\
         # Per replica, not shared. Budgets refill evenly; bursts are the values below.\n\
         # Trust NO forwarded headers by default. With N trusted proxies, parse exactly the N\n\
         # rightmost entries across comma-joined X-Forwarded-For header lines. Ignore their left\n\
         # prefix. Invalid/missing trusted entries return 400, never the proxy's shared bucket.\n\
         # Hops: 0..=16; IPv6 prefix: 0..=128; quotas: 1..=60000; max_keys: 1..=10000.\n\
         # Unknown keys are refused. IPv4-mapped IPv6 is IPv4; native IPv6 shares a network bucket.\n\
         trusted_proxy_hops = 0\n\
         ipv6_prefix_length = 64\n\
         max_keys = 10000\n\
         # Ordinary admission per minute: exhaustion returns resource_exhausted (429).\n\
         # Email identity: trim, Unicode NFKC, full lowercase, NFKC again, then validation.\n\
         # Full casefold is deliberately not used (sigma and sharp s keep lowercase semantics).\n\
         login_ip = 30\n\
         register_ip = 10\n\
         register_email = 5\n\
         verify_ip = 10\n\
         verify_email = 5\n\
         refresh_ip = 60\n\
         # Both budgets are checked/reserved before argon2; only an issued session releases them.\n\
         # Refused correct passwords, errors and cancellation spend capacity too.\n\
         # Per (canonical email, client network) per MINUTE; a remote network cannot spend it.\n\
         login_failed_network = 5\n\
         # Across all networks per HOUR; this backstop can temporarily refuse the owner too.\n\
         login_failed_email = 100\n\
         # Replacements per resolved user UUID per TEN minutes; exhaustion silently does nothing,\n\
         # returning the same response after identical password hashing, without changing rows or mail.\n\
         replace_email = 1\n\
         # Already-registered notices per address per HOUR; further notices are silently skipped.\n\
         notice_email = 1\n\
         # ChangePassword calls per client network per minute, before any password work. Its wrong\n\
         # current passwords are charged to the two login failure budgets above, as a sign-in's are.\n\
         change_password_ip = 10\n\
         # RequestPasswordReset per minute, per network and per address as typed, both before any\n\
         # database work: its 429 says nothing about whether the address has an account.\n\
         reset_request_ip = 10\n\
         reset_request_email = 5\n\
         # Reset mails per ACCOUNT per HOUR; further requests are silently dropped. The sender counts\n\
         # the account's links in the database, so the cap holds across replicas and has no overflow.\n\
         reset_mail = 3\n\
         # ResetPassword per minute: per network before the link is looked up, then per address of\n\
         # a live link. No password work runs for a dead link.\n\
         reset_ip = 10\n\
         reset_email = 5\n\
         # Fully refilled, unreserved keys are reclaimed before using overflow and periodically.\n\
         # After a scan, defer further scans until a tracked bucket can be full again.\n\
         # At capacity new keys share overflow, with the same period as the corresponding budget.\n\
         login_overflow = 30\n\
         login_failed_network_overflow = 5\n\
         login_failed_email_overflow = 100\n\
         register_overflow = 10\n\
         verify_overflow = 10\n\
         refresh_overflow = 60\n\
         replace_overflow = 1\n\
         notice_overflow = 1\n\
         change_password_overflow = 10\n\
         reset_request_overflow = 10\n\
         reset_overflow = 10\n",
        source.trim_end(),
    ))
}

/// `tests/<name>/helpers.rs`: the issuer the suite's router is built with.
fn plan_helpers(source: &str, snake: &str) -> Result<String> {
    let mut source = thread_through_build_router(source)?;
    let _ = write!(
        source,
        "\n/// The issuer every router in this suite is built with: `accounts::testing`'s settings and\n\
         /// its PUBLIC test-only key, through the constructor `main.rs` uses\n\
         /// (`cargo xtask add-auth-accounts`).\n\
         pub fn test_accounts() -> {snake}::auth::Accounts {{\n\
         \x20   {snake}::auth::Accounts::new(&accounts::testing::settings())\n\
         \x20       .expect(\"the test settings are a valid issuer\")\n\
         }}\n"
    );
    Ok(source)
}

/// Insert `test_accounts()` after `dead_pool()` in every `build_router(` call.
///
/// Every call, however many and however formatted: a scaffolded service routes them all through
/// one `build` helper, `services/api` spells out four. A call missed would keep the old arity and
/// fail to compile in the converted service, so none found is a refusal.
fn thread_through_build_router(source: &str) -> Result<String> {
    let mut out = String::with_capacity(source.len() + 128);
    let mut rest = source;
    let mut threaded = 0;
    while let Some(at) = rest.find("build_router(") {
        let after = at + "build_router(".len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let trimmed = tail.trim_start();
        let space = &tail[..tail.len() - trimmed.len()];
        if let Some(remainder) = trimmed.strip_prefix("dead_pool(),") {
            out.push_str(space);
            out.push_str("dead_pool(),");
            out.push_str(if space.is_empty() { " " } else { space });
            out.push_str("test_accounts(),");
            rest = remainder;
            threaded += 1;
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    if threaded == 0 {
        bail!("no `build_router(dead_pool(), ..)` call to build the suite's router with an issuer");
    }
    Ok(out)
}

/// `tests/<name>/auth.rs`: the routing table built with an issuer, and every `AuthService` method
/// classified, public or protected.
fn plan_auth_test(source: &str) -> Result<String> {
    let mut source = rustedit::apply(
        source,
        &[rustedit::Edit {
            what: "enumerate the routing table with an issuer",
            find: "register_services(Router::new(), dead_pool())",
            replace:
                "register_services(Router::new(), dead_pool(), crate::helpers::test_accounts())"
                    .to_owned(),
        }],
    )?;
    for method in PUBLIC_METHODS {
        source = rustedit::insert_into_const_list(&source, "PUBLIC", method)?;
    }
    for method in PROTECTED_METHODS {
        source = rustedit::insert_into_const_list(&source, "PROTECTED", method)?;
    }
    Ok(source)
}

// -------------------------------------------------------------------------------------------------
// The web part's edits (`--web`)
//
// Each runs on the conversion's planned text in a fresh `--web`, and on the text rustfmt left in
// add-web mode, so every anchor is one formatting does not move: a whole statement, a line of its
// own, an item found by name.
// -------------------------------------------------------------------------------------------------

/// `Cargo.toml`: the `web` feature on `accounts` (the one signal nix discovery and this command
/// read), and the translations the pages are worded in.
fn web_manifest(source: &str) -> Result<String> {
    let mut document: toml_edit::DocumentMut = source.parse()?;
    let dependencies = document
        .get_mut("dependencies")
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("the manifest has no [dependencies] table"))?;
    let accounts = dependencies
        .get_mut("accounts")
        .ok_or_else(|| anyhow::anyhow!("no `accounts` dependency to give the `web` feature"))?;
    // A `features` list a product already wrote is kept, entries and order, and `web` appended to
    // it (review of #152, LOW-2): replacing it would drop a feature the product chose.
    let table = accounts.as_table_like_mut().ok_or_else(|| {
        anyhow::anyhow!("the `accounts` dependency is neither a table nor an inline table")
    })?;
    if let Some(existing) = table.get_mut("features") {
        let features = existing.as_array_mut().ok_or_else(|| {
            anyhow::anyhow!("the `accounts` dependency's `features` is not a list")
        })?;
        if !features
            .iter()
            .any(|feature| feature.as_str() == Some("web"))
        {
            features.push("web");
        }
    } else {
        let mut features = toml_edit::Array::new();
        features.push("web");
        table.insert("features", toml_edit::value(features));
    }
    if let Some(inline) = accounts.as_inline_table_mut() {
        // Laid out afresh: an inserted key keeps the previous last value's trailing space, and
        // `{ path = ".." , features = .. }` is not what taplo writes.
        inline.fmt();
    }
    if !dependencies.contains_key("i18n") {
        let mut path = toml_edit::InlineTable::new();
        path.insert("path", "../../crates/i18n".into());
        dependencies.insert(
            "i18n",
            toml_edit::Item::Value(toml_edit::Value::InlineTable(path)),
        );
        if let Some(mut key) = dependencies.key_mut("i18n") {
            key.leaf_decor_mut().set_prefix(
                "# The sign-in pages' words (`auth.*`), in the language the browser asks for.\n",
            );
        }
    }
    Ok(document.to_string())
}

/// `src/auth/mod.rs`: the two modules, and the issuer validated and kept as a web issuer's, so
/// the routes take their key from the one value every call site already has.
fn web_auth_mod(source: &str) -> Result<String> {
    let source = rustedit::insert_mod(source, "pub mod pages;", "pub mod service;")?;
    let source = rustedit::insert_mod(&source, "pub mod web;", "pub mod service;")?;
    rustedit::apply(
        &source,
        &[
            rustedit::Edit {
                what: "say what the web modules are",
                find: "//! outbox) and [`sweeper`] (the task that deletes expired tokens).\n",
                replace: "//! outbox) and [`sweeper`] (the task that deletes expired tokens).\n\
                          //!\n\
                          //! With `--web`, [`web`] serves the browser's sign-in pages ([`pages`]) and ADR \
                          0029's\n\
                          //! session cookie, over the same [`service::Auth`].\n"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "keep the web settings in the issuer",
                find: "    limiter: Arc<accounts::rate_limit::Limiter>,\n}",
                replace: "    limiter: Arc<accounts::rate_limit::Limiter>,\n    \
                          web: accounts::settings::WebSettings,\n}"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "validate the issuer as a web issuer",
                find: "        settings.validate_issuer()?;\n",
                replace: "        // A web issuer (`--web`): the cookie key is required where a plain issuer \
                          refuses\n        \
                          // it, and `public_url` must be the origin browsers use.\n        \
                          let web = settings.validate_web_issuer()?;\n"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "keep the web settings",
                find: "            limiter: Arc::new(accounts::rate_limit::Limiter::new(&settings.rate_limit)?),\n        \
                       })",
                replace: "            limiter: Arc::new(accounts::rate_limit::Limiter::new(&settings.rate_limit)?),\n            \
                          web,\n        })"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "hand the web settings to the routes",
                find: "    pub fn limiter(&self) -> &accounts::rate_limit::Limiter {\n        \
                       &self.limiter\n    }\n",
                replace: "    pub fn limiter(&self) -> &accounts::rate_limit::Limiter {\n        \
                          &self.limiter\n    }\n\n    \
                          /// What the web routes need from `[auth]`: the cookie key and the browsers' \
                          origin,\n    \
                          /// checked when this issuer was built.\n    \
                          #[must_use]\n    \
                          pub const fn web(&self) -> &accounts::settings::WebSettings {\n        \
                          &self.web\n    }\n"
                    .to_owned(),
            },
        ],
    )
}

/// `src/config.rs`: the web issuer's validation at load, which requires `cookie_key` by name.
fn web_config(source: &str) -> Result<String> {
    rustedit::apply(
        source,
        &[rustedit::Edit {
            what: "validate the auth section as a web issuer's",
            find: ".validate(std::env::var(settings::PROFILE_VAR).ok().as_deref())?;",
            replace: ".validate_web(std::env::var(settings::PROFILE_VAR).ok().as_deref())?;"
                .to_owned(),
        }],
    )
}

/// `src/startup.rs`: the routes built beside the JWKS and merged after it, so they sit at the
/// root, before the SPA fallback and inside every layer.
fn web_startup(source: &str) -> Result<String> {
    rustedit::apply(
        source,
        &[
            rustedit::Edit {
                what: "build the web routes beside the JWKS",
                find: "let jwks = accounts.routes();\n",
                replace: "let jwks = accounts.routes();\n    \
                          // The browser's sign-in pages and ADR 0029's session cookie (`--web`).\n    \
                          let auth_web = crate::auth::web::routes(&accounts, db.clone());\n"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "mount the web routes after the JWKS",
                find: ".merge(jwks)",
                replace: ".merge(jwks)\n        \
                          // `/auth/*`, at the root like the JWKS: before the SPA fallback, inside the\n        \
                          // RPC layer and the request timeout.\n        \
                          .merge(auth_web)"
                    .to_owned(),
            },
        ],
    )
}

/// `config/<name>.toml`: the deployment's cookie key named beside its other secrets, and what
/// `public_url` and `refresh_ip` mean once browsers use them.
fn web_settings_toml(source: &str) -> Result<String> {
    rustedit::apply(
        source,
        &[
            rustedit::Edit {
                what: "name the cookie key a deployment supplies",
                find: "#   [auth.issuer] published_keys: public PEMs still accepted during a key rotation\n",
                replace: "#   [auth.issuer] published_keys: public PEMs still accepted during a key rotation\n\
                          #   cookie_key   the web session cookie's key (`--web`), a secret, through\n\
                          #     APP__AUTH__COOKIE_KEY_FILE. Generate with: openssl rand -base64 32\n\
                          # With the web pages, public_url is also the origin BROWSERS use: the CSRF check\n\
                          # compares their `Origin` with it. In development behind Trunk that is Trunk's\n\
                          # origin (http://127.0.0.1:<its port>), not this service's.\n"
                    .to_owned(),
            },
            rustedit::Edit {
                what: "say what refresh_ip covers with the web pages",
                find: "refresh_ip = 60\n",
                replace: "# With the web pages, every open tab refreshes about every 12 minutes: 60 covers \
                          some\n\
                          # 700 tabs behind one address (an office network). Raise it for more.\n\
                          refresh_ip = 60\n"
                    .to_owned(),
            },
        ],
    )
}

/// A test file's settings, as a web issuer's: `accounts::testing::web_settings()`, which carries
/// the test cookie key `Accounts::new` then requires.
fn web_test_settings(source: &str) -> Result<String> {
    if !source.contains(PLAIN_TEST_SETTINGS) {
        bail!("no `{PLAIN_TEST_SETTINGS}` to build the suite's issuer as a web issuer");
    }
    Ok(source.replace(PLAIN_TEST_SETTINGS, WEB_TEST_SETTINGS))
}

/// `tests/<name>/accounts_pg.rs`: a web issuer's settings, and the web routes' Postgres flows as a
/// module of this one. A sibling module could not share its drains' one inbox, and a drain in
/// either suite may claim the other's mail.
fn web_accounts_pg_test(source: &str) -> Result<String> {
    let mut source = web_test_settings(source)?;
    if !source.ends_with('\n') {
        source.push('\n');
    }
    source.push_str(
        "\n/// The web routes' flows (`--web`), sharing this suite's database, drains and inbox.\n\
         #[path = \"accounts_web_pg.rs\"]\n\
         mod web;\n",
    );
    Ok(source)
}

/// `tests/<name>/accounts.rs`: a web issuer's settings, a complete deployment that includes the
/// cookie key, and no test that a cookie key is refused, which is now the opposite of the truth
/// (`accounts_web.rs` tests the web half of W22 instead).
fn web_accounts_test(source: &str) -> Result<String> {
    let mut source = web_test_settings(source)?;
    let enough = rustedit::item_span(
        &source,
        "fn a_public_url_a_key_and_smtp_settings_from_the_environment_are_enough(",
    )?;
    let complete = rustedit::apply(
        &source[enough.clone()],
        &[rustedit::Edit {
            what: "add the cookie key to a complete deployment",
            find: "(\"APP__AUTH__EMAIL__SMTP__TLS\", \"implicit\"),\n",
            replace: "(\"APP__AUTH__EMAIL__SMTP__TLS\", \"implicit\"),\n        \
                      (\"APP__AUTH__COOKIE_KEY\", accounts::testing::COOKIE_KEY),\n"
                .to_owned(),
        }],
    )?;
    source.replace_range(enough, &complete);
    let refused = rustedit::item_span(
        &source,
        "fn a_cookie_key_is_refused_by_name_on_an_issuer_without_web_pages(",
    )?;
    source.replace_range(refused, "");
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::fixtures::{scaffolded_service, service_with_database, tree};

    /// The migration version every conversion here is handed, as replay would hand a recorded one.
    const STAMP: &str = "20261115_120000";

    /// What `cli new` leaves: the template's manifest without the block it strips, and its
    /// `versions.toml`. In the template, renamed or unclosed markers are an assertion, not a
    /// silent no-op: the same refusal `fixtures::strip_template_only` makes. These tests also
    /// run inside a generated product (the nightly's `check-template yes` runs the product's
    /// suite), whose manifest `cli new` already stripped. There the manifest stands in for
    /// itself, and a leftover marker means `cli new` failed to strip it.
    fn give_the_workspace(root: &Path) {
        let real = crate::repo::root();
        let manifest = std::fs::read_to_string(real.join("Cargo.toml")).expect("read Cargo.toml");
        let mut out = Vec::new();
        let mut inside = false;
        let mut saw_begin = false;
        for line in manifest.lines() {
            if line.starts_with("# --- template-only") {
                inside = true;
                saw_begin = true;
            } else if line.starts_with("# --- end template-only") {
                inside = false;
            } else if !inside {
                out.push(line);
            }
        }
        if skip_without_template() {
            assert!(
                !saw_begin,
                "this product's Cargo.toml still has a `# --- template-only` block — \
                 `cli new` should have stripped it"
            );
        } else {
            assert!(
                saw_begin,
                "the template's Cargo.toml has no `# --- template-only` marker — it changed \
                 shape and this fixture no longer stands in for a product"
            );
        }
        assert!(
            !inside,
            "the template's Cargo.toml has a `# --- template-only` marker that is never \
             closed with `# --- end template-only`"
        );
        std::fs::write(root.join("Cargo.toml"), out.join("\n") + "\n").expect("write Cargo.toml");
        std::fs::copy(real.join("versions.toml"), root.join("versions.toml"))
            .expect("copy versions.toml");
    }

    fn skip_without_template() -> bool {
        !crate::repo::root().join("templates/service").is_dir()
    }

    fn converted(root: &Path) -> (Service, Outcome) {
        let service = service_with_database(root);
        give_the_workspace(root);
        let outcome = convert(&service, STAMP).expect("a service with a database converts");
        (service, outcome)
    }

    #[test]
    fn a_service_with_a_database_becomes_the_issuer() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (service, outcome) = converted(dir.path());
        assert!(outcome.crates.accounts && outcome.crates.oidc);

        let prefix = format!("{}/", service.dir.display());
        let files: std::collections::BTreeMap<String, String> = tree(&service.dir)
            .into_iter()
            .map(|(path, text)| (path.trim_start_matches(&prefix).to_owned(), text))
            .collect();
        for path in [
            "src/auth/mod.rs",
            "src/auth/store.rs",
            "src/auth/service.rs",
            "src/auth/mail.rs",
            "src/auth/sweeper.rs",
            "tests/demo/accounts.rs",
            "tests/demo/accounts_pg.rs",
        ] {
            assert!(files.contains_key(path), "{path} was not written");
        }
        assert!(
            files.keys().any(|path| path.starts_with("src/migrations/m")
                && path.ends_with("_create_accounts.rs")),
            "the migration"
        );
        let main = &files["src/main.rs"];
        assert!(!main.contains("identity::NoIdentities);"), "{main}");
        assert!(
            main.contains("demo::auth::Accounts::new(&settings.auth)"),
            "{main}"
        );
        assert!(
            main.contains("demo::auth::sweeper::spawn_sweeper(db.clone(), accounts.clone());"),
            "the sweeper starts beside the outbox sender: {main}"
        );
        let migration_file = files
            .iter()
            .find(|(path, _)| path.ends_with("_create_accounts.rs"))
            .map(|(_, text)| text)
            .expect("the migration");
        assert!(
            migration_file.contains("refresh_tokens_expires ON refresh_tokens (expires_at)"),
            "the sweeper's index"
        );
        let startup = &files["src/startup.rs"];
        assert!(
            startup.contains("Arc::new(accounts.service(db))"),
            "{startup}"
        );
        assert!(startup.contains(".merge(jwks)"), "{startup}");
        assert!(!startup.contains("let _ = &db;"), "{startup}");
        let config = &files["src/config.rs"];
        assert!(
            config.contains("pub auth: accounts::AuthSettings,"),
            "{config}"
        );
        assert!(config.contains("settings.auth.validate("), "{config}");
        let auth = &files["tests/demo/auth.rs"];
        let public = rustedit::read_const_list(auth, "PUBLIC").expect("a PUBLIC list");
        let protected = rustedit::read_const_list(auth, "PROTECTED").expect("a PROTECTED list");
        for method in PUBLIC_METHODS {
            assert!(
                public.iter().any(|listed| listed == method),
                "{method} is not classified public"
            );
        }
        for method in PROTECTED_METHODS {
            assert!(
                protected.iter().any(|listed| listed == method),
                "{method} is not classified protected"
            );
        }
        let toml = &files["config/demo.toml"];
        assert!(toml.contains("require_email_verification = true"), "{toml}");
        let migrations = &files["src/migrations/mod.rs"];
        assert!(
            migrations.contains("_create_accounts::Migration)"),
            "{migrations}"
        );

        assert!(dir.path().join("proto/auth/v1/auth.proto").is_file());
        assert!(dir.path().join("crates/accounts/Cargo.toml").is_file());
        assert!(dir.path().join("crates/oidc/Cargo.toml").is_file());
        let root = std::fs::read_to_string(dir.path().join("Cargo.toml")).expect("Cargo.toml");
        assert!(
            root.contains("# --- added by cargo xtask add-auth-accounts ---"),
            "{root}"
        );
        assert!(root.contains("argon2 = "), "{root}");
        assert!(root.contains("jsonwebtoken = "), "{root}");
        let manifest: toml::Value =
            toml::from_str(&root).expect("the workspace manifest still parses");
        for name in ["argon2", "blake2"] {
            assert_eq!(
                manifest["profile"]["dev"]["package"][name]["opt-level"].as_integer(),
                Some(3)
            );
        }
    }

    #[test]
    fn the_migration_is_named_by_the_version_it_is_handed() {
        // Replay ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)) runs the recorded `--timestamp` again: the file must be the same one.
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (service, _) = converted(dir.path());
        assert!(
            service
                .src(&format!("migrations/m{STAMP}_create_accounts.rs"))
                .is_file(),
            "the migration is not named by the version it was handed"
        );
        let migrations =
            std::fs::read_to_string(service.src("migrations/mod.rs")).expect("migrations/mod.rs");
        assert!(
            migrations.contains(&format!("m{STAMP}_create_accounts::Migration")),
            "{migrations}"
        );
    }

    #[test]
    fn an_impossible_version_is_refused_without_writing_anything() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        let before = tree(dir.path());
        convert(&service, "20991399_999999").expect_err("not a real UTC time");
        assert_eq!(tree(dir.path()), before, "nothing was written");
    }

    #[test]
    fn the_example_service_converts_too() {
        // `services/api` is not the scaffolded shape: it clones the pool into register_services,
        // its probes take the pool, and its helpers spell out four `build_router` calls. It is
        // the service the pipeline's VM tests are written for, so it is the one they prove.
        let real = crate::repo::root().join("services/api");
        if !real.join("src/startup.rs").is_file() {
            return;
        }
        // Only the example as shipped. A product's own `services/api` may already run an auth
        // mode (the check-archetypes probe converts it to OIDC first), and refusing that is the
        // generator being right; `just check-archetypes` converts and runs an unconverted one.
        let manifest = std::fs::read_to_string(real.join("Cargo.toml")).expect("Cargo.toml");
        let dependencies = manifest
            .parse::<toml::Table>()
            .expect("the manifest parses")
            .get("dependencies")
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        if dependencies.contains_key("oidc") || dependencies.contains_key("accounts") {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        crate::api::fixtures::copy_rendered(
            &real,
            &dir.path().join("services/api"),
            &crate::scaffold::Sentinels::new("api"),
        );
        give_the_workspace(dir.path());
        let service = Service {
            root: dir.path().to_path_buf(),
            dir: dir.path().join("services/api"),
            name: "api".to_owned(),
        };
        convert(&service, STAMP).expect("the example service converts");
        let startup = std::fs::read_to_string(service.src("startup.rs")).expect("startup.rs");
        assert!(
            startup.contains("register_services(Router::new(), db.clone(), accounts)"),
            "{startup}"
        );
        assert!(startup.contains(".merge(jwks)"), "{startup}");
        assert!(
            startup.contains("Arc::new(accounts.service(db))"),
            "{startup}"
        );
        let helpers =
            std::fs::read_to_string(service.dir.join("tests/api/helpers.rs")).expect("helpers.rs");
        assert_eq!(helpers.matches("test_accounts(),").count(), 4, "{helpers}");
        let test = std::fs::read_to_string(service.dir.join("tests/api/accounts.rs"))
            .expect("accounts.rs");
        assert!(
            test.contains("CounterServiceClient"),
            "the Whoami contract is read, not guessed"
        );
    }

    #[test]
    fn a_service_without_a_database_is_refused_naming_add_database() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = scaffolded_service(dir.path());
        give_the_workspace(dir.path());
        let before = tree(dir.path());
        let error = convert(&service, STAMP)
            .expect_err("no database")
            .to_string();
        assert!(format!("{error:#}").contains("add-database") || error.contains("database"));
        assert_eq!(tree(dir.path()), before, "nothing was written");
    }

    #[test]
    fn a_service_that_verifies_oidc_is_refused_naming_add_auth_oidc_and_the_reverse() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        auth::convert(&service, &auth::Options::default()).expect("OIDC first");
        let before = tree(dir.path());
        let error = convert(&service, STAMP)
            .expect_err("one mode per service")
            .to_string();
        assert!(error.contains("add-auth-oidc"), "{error}");
        assert_eq!(tree(dir.path()), before, "nothing was written");

        let other = tempfile::tempdir().expect("a temporary directory");
        let (service, _) = converted(other.path());
        let error = auth::convert(&service, &auth::Options::default())
            .expect_err("one mode per service")
            .to_string();
        assert!(error.contains("add-auth-accounts"), "{error}");
    }

    #[test]
    fn running_it_twice_is_refused_and_writes_nothing() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (service, _) = converted(dir.path());
        let before = tree(dir.path());
        let error = convert(&service, STAMP)
            .expect_err("already the issuer")
            .to_string();
        assert!(error.contains("already its own token issuer"), "{error}");
        assert_eq!(tree(dir.path()), before);
    }

    #[test]
    fn an_existing_crate_is_left_as_it_is_and_only_wired() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        let marker = dir.path().join("crates/accounts/Cargo.toml");
        std::fs::create_dir_all(marker.parent().expect("a parent")).expect("mkdir");
        std::fs::write(&marker, "# the product's own\n").expect("write");
        std::fs::create_dir_all(dir.path().join("crates/oidc")).expect("mkdir");
        std::fs::write(
            dir.path().join("crates/oidc/Cargo.toml"),
            "# the product's own\n",
        )
        .expect("write");
        let manifest = dir.path().join("Cargo.toml");
        let mut document = std::fs::read_to_string(&manifest)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        document["profile"]["dev"]["package"]["argon2"]["opt-level"] = 2.into();
        std::fs::write(&manifest, document.to_string()).unwrap();
        let outcome = convert(&service, STAMP).expect("converts");
        assert!(!outcome.crates.accounts && !outcome.crates.oidc);
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read"),
            "# the product's own\n"
        );
        let document: toml::Value =
            toml::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
        assert_eq!(
            document["profile"]["dev"]["package"]["argon2"]["opt-level"].as_integer(),
            Some(2)
        );
        assert_eq!(
            document["profile"]["dev"]["package"]["blake2"]["opt-level"].as_integer(),
            Some(3)
        );
    }

    #[test]
    fn the_embedded_crate_is_the_crate() {
        let crate_dir = crate::repo::root().join("crates/accounts");
        if !crate_dir.join("Cargo.toml").is_file() {
            return;
        }
        for (path, embedded) in ACCOUNTS_FILES {
            let real = std::fs::read_to_string(crate_dir.join(path))
                .unwrap_or_else(|error| panic!("crates/accounts/{path}: {error}"));
            assert!(
                real == *embedded,
                "tools/xtask/fixtures/accounts/{path} is not crates/accounts/{path}. Refresh it with\n\n    \
                 cp -r crates/accounts/src tools/xtask/fixtures/accounts/ && \
                 cp crates/accounts/Cargo.toml tools/xtask/fixtures/accounts/Cargo.toml.in"
            );
        }
        let mut on_disk = Vec::new();
        let mut walk = vec![crate_dir.clone()];
        while let Some(dir) = walk.pop() {
            for entry in std::fs::read_dir(&dir).expect("read crates/accounts") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    walk.push(path);
                } else {
                    on_disk.push(
                        path.strip_prefix(&crate_dir)
                            .expect("under the crate")
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        on_disk.sort();
        let mut embedded: Vec<&str> = ACCOUNTS_FILES.iter().map(|(path, _)| *path).collect();
        embedded.sort_unstable();
        assert_eq!(
            on_disk.iter().map(String::as_str).collect::<Vec<_>>(),
            embedded,
            "crates/accounts and ACCOUNTS_FILES list different files"
        );
    }

    #[test]
    fn the_workspace_entries_are_the_ones_the_command_writes() {
        let text =
            std::fs::read_to_string(crate::repo::root().join("Cargo.toml")).expect("Cargo.toml");
        if !text.contains("# --- template-only") {
            return;
        }
        assert!(
            text.contains(WORKSPACE_DEPENDENCIES),
            "the template-only block in Cargo.toml is not \
             tools/xtask/fixtures/accounts/workspace-dependencies.toml; edit one, copy it into the other"
        );
        let root: toml::Value = toml::from_str(&text).expect("root manifest");
        let profile: toml::Value = toml::from_str(DEV_PROFILE).expect("embedded dev profile");
        for name in ["argon2", "blake2"] {
            assert_eq!(
                root["profile"]["dev"]["package"][name],
                profile["profile"]["dev"]["package"][name]
            );
        }
    }

    #[test]
    fn every_auth_service_method_in_the_contract_is_classified() {
        // The proto and PUBLIC ∪ PROTECTED are two spellings of one set; a method added to one
        // and not the other fails the converted service's `every_registered_method_is_classified`.
        // Disjoint, too: a method in both lists is one nobody decided about.
        let mut declared: Vec<String> = PROTO
            .lines()
            .filter_map(|line| line.trim().strip_prefix("rpc "))
            .filter_map(|rest| rest.split('(').next())
            .map(|name| format!("auth.v1.AuthService/{}", name.trim()))
            .collect();
        declared.sort();
        let mut classified: Vec<&str> = PUBLIC_METHODS
            .iter()
            .chain(PROTECTED_METHODS)
            .copied()
            .collect();
        classified.sort_unstable();
        assert_eq!(declared, classified);
        assert!(
            PUBLIC_METHODS
                .iter()
                .all(|method| !PROTECTED_METHODS.contains(method)),
            "a method is classified both public and protected"
        );
    }

    // ---------------------------------------------------------------------------------------------
    // --web
    // ---------------------------------------------------------------------------------------------

    /// What `cli new` leaves of `crates/i18n`: its manifest and the shared locales, `en` and `hr`.
    fn give_the_translations(root: &Path) {
        let real = crate::repo::root().join("crates/i18n");
        let common = root.join("crates/i18n/locales/common");
        std::fs::create_dir_all(&common).expect("mkdir");
        std::fs::copy(real.join("Cargo.toml"), root.join("crates/i18n/Cargo.toml"))
            .expect("copy the i18n manifest");
        for locale in ["en", "hr"] {
            std::fs::copy(
                real.join(format!("locales/common/{locale}.toml")),
                common.join(format!("{locale}.toml")),
            )
            .expect("copy a common locale");
        }
    }

    /// A product a `--web` run can be pointed at: a service with a database, the workspace, the
    /// translations, and the repository's rustfmt configuration (so formatting is the real one).
    fn web_ready(root: &Path) -> Service {
        let service = service_with_database(root);
        give_the_workspace(root);
        give_the_translations(root);
        let rustfmt = crate::repo::root().join("rustfmt.toml");
        if rustfmt.is_file() {
            std::fs::copy(rustfmt, root.join("rustfmt.toml")).expect("copy rustfmt.toml");
        }
        service
    }

    /// One run, written but not formatted (no process spawned).
    fn run(service: &Service, web: bool) -> Result<Outcome> {
        plan(service, STAMP, web)?.commit(service)
    }

    /// `tree`, keyed by the path under `root`.
    fn relative_tree(root: &Path) -> std::collections::BTreeMap<String, String> {
        let prefix = format!("{}/", root.display());
        tree(root)
            .into_iter()
            .map(|(path, text)| (path.trim_start_matches(&prefix).to_owned(), text))
            .collect()
    }

    #[test]
    fn adding_web_later_equals_adding_it_first() {
        // Design §9.1: replaying `[add-auth-accounts svc]`, `[add-auth-accounts svc --web]` must
        // write what `[add-auth-accounts svc --web]` writes, rustfmt included — the later run
        // edits files rustfmt has already laid out, the first edits the planned texts.
        if skip_without_template() {
            return;
        }
        let _serial = crate::serial();
        let first = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(first.path());
        let outcome = generate(&service, STAMP, true).expect("a fresh --web");
        assert!(outcome.converted && outcome.web);

        let later = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(later.path());
        let outcome = generate(&service, STAMP, false).expect("the issuer first");
        assert!(outcome.converted && !outcome.web);
        let outcome = generate(&service, STAMP, true).expect("then its web pages");
        assert!(!outcome.converted && outcome.web);
        assert!(
            !outcome.crates.accounts && !outcome.crates.oidc,
            "add-web mode writes no crate"
        );

        let (first, later) = (relative_tree(first.path()), relative_tree(later.path()));
        // The proof is only as strong as the formatting between the two runs: where rustfmt is
        // there, the generated suite must show it ran (the fixture's one-line pair is split).
        if std::process::Command::new("rustfmt")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            let suite = &later["services/demo/tests/demo/accounts.rs"];
            assert!(
                !suite.contains("PUBLIC_URL, signing_key(),"),
                "rustfmt ran: {suite}"
            );
        }
        let paths = |tree: &std::collections::BTreeMap<String, String>| {
            tree.keys().cloned().collect::<Vec<_>>()
        };
        assert_eq!(paths(&first), paths(&later), "the same files");
        // Every page and template, 3c's reset and change included, and the suite edits that find
        // their tests by name (`web_accounts_test`), in both trees.
        for tree in [&first, &later] {
            for (path, _) in WEB_FILES {
                assert!(
                    tree.contains_key(&format!("services/demo/src/auth/{path}")),
                    "{path}"
                );
            }
            let suite = &tree["services/demo/tests/demo/accounts.rs"];
            assert!(
                !suite
                    .contains("fn a_cookie_key_is_refused_by_name_on_an_issuer_without_web_pages("),
                "the plain issuer's refusal test went"
            );
            assert!(
                suite.contains("(\"APP__AUTH__COOKIE_KEY\", accounts::testing::COOKIE_KEY),"),
                "the complete deployment has the key"
            );
            let pg = &tree["services/demo/tests/demo/accounts_pg.rs"];
            assert!(
                pg.ends_with("#[path = \"accounts_web_pg.rs\"]\nmod web;\n"),
                "the web flows"
            );
            assert!(
                tree["services/demo/tests/demo/accounts_web_pg.rs"]
                    .contains("async fn change_racing_sign_out_everywhere()"),
                "3c's flows"
            );
        }
        for (path, text) in &first {
            assert!(
                &later[path] == text,
                "{path} differs between a fresh --web and adding it later:\n--- fresh\n{text}\n--- later\n{}",
                later[path]
            );
        }
    }

    #[test]
    fn web_writes_the_feature_routes_pages_locales_and_tests() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        let outcome = run(&service, true).expect("a fresh --web");
        assert!(outcome.converted && outcome.web && outcome.untranslated.is_empty());
        let files = relative_tree(&service.dir);

        assert!(
            files["Cargo.toml"].contains(
                "\naccounts = { path = \"../../crates/accounts\", features = [\"web\"] }\n"
            ),
            "laid out as taplo writes it: {}",
            files["Cargo.toml"]
        );
        let manifest: toml::Value = toml::from_str(&files["Cargo.toml"]).expect("the manifest");
        let accounts = &manifest["dependencies"]["accounts"];
        assert_eq!(accounts["features"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            accounts["features"][0].as_str(),
            Some("web"),
            "nix's one signal"
        );
        assert_eq!(
            manifest["dependencies"]["i18n"]["path"].as_str(),
            Some("../../crates/i18n")
        );
        for (path, contents) in WEB_FILES {
            assert_eq!(&files[&format!("src/auth/{path}")], contents, "{path}");
        }
        let auth = &files["src/auth/mod.rs"];
        for needle in [
            "pub mod pages;",
            "pub mod web;",
            "let web = settings.validate_web_issuer()?;",
            "web: accounts::settings::WebSettings,",
            "pub const fn web(&self) -> &accounts::settings::WebSettings {",
        ] {
            assert!(auth.contains(needle), "{needle}: {auth}");
        }
        assert!(!auth.contains("settings.validate_issuer()?;"), "{auth}");
        let startup = &files["src/startup.rs"];
        assert!(
            startup.contains("let auth_web = crate::auth::web::routes(&accounts, db.clone());"),
            "{startup}"
        );
        let jwks = startup.find(".merge(jwks)").expect("the JWKS");
        let web = startup.find(".merge(auth_web)").expect("the web routes");
        assert!(jwks < web, "after the JWKS, inside build_router: {startup}");
        assert!(
            files["src/config.rs"].contains(".validate_web("),
            "the web half of W22"
        );
        let toml = &files["config/demo.toml"];
        assert!(toml.contains("APP__AUTH__COOKIE_KEY_FILE"), "{toml}");
        assert!(
            !toml.contains("\ncookie_key"),
            "a secret, never a committed value: {toml}"
        );

        let tests = |name: &str| &files[&format!("tests/demo/{name}")];
        assert!(tests("main.rs").contains("mod accounts_web;"));
        assert!(tests("helpers.rs").contains(WEB_TEST_SETTINGS));
        for name in ["helpers.rs", "accounts.rs", "accounts_pg.rs"] {
            assert!(!tests(name).contains(PLAIN_TEST_SETTINGS), "{name}");
        }
        assert!(
            !tests("accounts.rs")
                .contains("fn a_cookie_key_is_refused_by_name_on_an_issuer_without_web_pages("),
            "the plain issuer's half of W22 is the opposite of true here"
        );
        assert!(
            tests("accounts.rs")
                .contains("(\"APP__AUTH__COOKIE_KEY\", accounts::testing::COOKIE_KEY),")
        );
        assert!(
            tests("accounts_pg.rs").ends_with("#[path = \"accounts_web_pg.rs\"]\nmod web;\n"),
            "the web flows share the suite's drains"
        );
        for name in ["accounts_web.rs", "accounts_web_pg.rs"] {
            let test = tests(name);
            assert!(
                !test.contains("__snake__") && !test.contains("@PKG@"),
                "{name}"
            );
        }

        let locales = dir.path().join("crates/i18n/locales/pages/auth");
        assert_eq!(
            std::fs::read_to_string(locales.join("en.toml")).unwrap(),
            LOCALE_EN
        );
        assert_eq!(
            std::fs::read_to_string(locales.join("hr.toml")).unwrap(),
            LOCALE_HR
        );
    }

    #[test]
    fn web_on_an_issuer_installs_only_the_web_part() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        run(&service, false).expect("the issuer");
        let before = relative_tree(dir.path());
        let outcome = run(&service, true).expect("its web pages");
        assert!(!outcome.converted && outcome.web);
        let after = relative_tree(dir.path());
        for (path, text) in &before {
            let untouched = path.starts_with("crates/")
                || path.starts_with("proto/")
                || path.contains("/migrations/")
                || path == "Cargo.toml";
            if untouched {
                assert_eq!(&after[path], text, "{path}: add-web mode leaves it alone");
            }
        }
    }

    #[test]
    fn adding_web_twice_is_refused_and_writes_nothing() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        run(&service, true).expect("a fresh --web");
        let before = tree(dir.path());
        let error = run(&service, true).expect_err("already web").to_string();
        assert!(error.contains("already serves the web routes"), "{error}");
        let error = run(&service, false)
            .expect_err("already the issuer")
            .to_string();
        assert!(error.contains("already its own token issuer"), "{error}");
        assert_eq!(tree(dir.path()), before, "nothing was written");
    }

    #[test]
    fn web_keeps_the_features_a_manifest_already_lists() {
        // Review of #152, LOW-2: `web` is appended to a list a product wrote, never put in its
        // place, and not added twice; the layout is still the one taplo writes.
        let manifest = |accounts: &str| {
            format!("[package]\nname = \"demo\"\n\n[dependencies]\n{accounts}\nserde = \"1\"\n")
        };
        for (before, after) in [
            (
                "accounts = { path = \"../../crates/accounts\" }",
                "accounts = { path = \"../../crates/accounts\", features = [\"web\"] }",
            ),
            (
                "accounts = { path = \"../../crates/accounts\", features = [\"testing\"] }",
                "accounts = { path = \"../../crates/accounts\", features = [\"testing\", \"web\"] }",
            ),
            (
                "accounts = { path = \"../../crates/accounts\", default-features = false, features = [\"b\", \"a\"] }",
                "accounts = { path = \"../../crates/accounts\", default-features = false, features = [\"b\", \"a\", \"web\"] }",
            ),
            (
                "accounts = { path = \"../../crates/accounts\", features = [\"web\"] }",
                "accounts = { path = \"../../crates/accounts\", features = [\"web\"] }",
            ),
        ] {
            let edited = web_manifest(&manifest(before)).expect("edited");
            assert!(
                edited.contains(&format!("\n{after}\n")),
                "{before}:\n{edited}"
            );
            assert_eq!(edited.matches("\"web\"").count(), 1, "{edited}");
        }
        let table = "[package]\nname = \"demo\"\n\n[dependencies.accounts]\npath = \"../../crates/accounts\"\nfeatures = [\"testing\"]\n";
        let edited: toml::Value = toml::from_str(&web_manifest(table).expect("edited")).unwrap();
        assert_eq!(
            edited["dependencies"]["accounts"]["features"],
            toml::Value::Array(vec!["testing".into(), "web".into()])
        );
        let error = web_manifest(&manifest(
            "accounts = { path = \"../../crates/accounts\", features = \"web\" }",
        ))
        .expect_err("not a list")
        .to_string();
        assert!(error.contains("`features` is not a list"), "{error}");
    }

    #[test]
    fn half_a_web_issuer_is_refused_either_way() {
        if skip_without_template() {
            return;
        }
        for half in ["the feature", "the routes"] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let service = web_ready(dir.path());
            run(&service, false).expect("the issuer");
            if half == "the feature" {
                let manifest = service.dir.join("Cargo.toml");
                let text = std::fs::read_to_string(&manifest).unwrap();
                std::fs::write(&manifest, web_manifest(&text).unwrap()).unwrap();
            } else {
                std::fs::write(service.src("auth/web.rs"), "// by hand\n").unwrap();
            }
            let before = tree(dir.path());
            for web in [true, false] {
                let error = run(&service, web).expect_err("half a shape").to_string();
                assert!(
                    error.contains("half a web issuer"),
                    "{half}, --web {web}: {error}"
                );
                assert!(error.contains("does not repair another"), "{error}");
            }
            assert_eq!(tree(dir.path()), before, "{half}: nothing was written");
        }
    }

    #[test]
    fn web_is_refused_where_the_issuer_is() {
        if skip_without_template() {
            return;
        }
        // No database.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = scaffolded_service(dir.path());
        give_the_workspace(dir.path());
        give_the_translations(dir.path());
        let before = tree(dir.path());
        let error = format!("{:#}", run(&service, true).expect_err("no database"));
        assert!(error.contains("database"), "{error}");
        assert_eq!(tree(dir.path()), before);

        // An OIDC verifier.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        auth::convert(&service, &auth::Options::default()).expect("OIDC first");
        let before = tree(dir.path());
        let error = run(&service, true)
            .expect_err("one mode per service")
            .to_string();
        assert!(error.contains("add-auth-oidc"), "{error}");
        assert_eq!(tree(dir.path()), before);
    }

    #[test]
    fn web_refuses_a_taken_namespace_or_no_translations_crate() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        std::fs::create_dir_all(dir.path().join("crates/i18n/locales/pages/auth")).unwrap();
        let before = tree(dir.path());
        let error = run(&service, true)
            .expect_err("a taken namespace")
            .to_string();
        assert!(error.contains("crates/i18n/locales/pages/auth"), "{error}");
        assert_eq!(tree(dir.path()), before);

        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        let before = tree(dir.path());
        let error = run(&service, true).expect_err("no crates/i18n").to_string();
        assert!(error.contains("crates/i18n"), "{error}");
        assert_eq!(tree(dir.path()), before);
    }

    #[test]
    fn extra_product_locales_get_an_untranslated_copy() {
        if skip_without_template() {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = web_ready(dir.path());
        let common = dir.path().join("crates/i18n/locales/common");
        std::fs::remove_file(common.join("hr.toml")).unwrap();
        std::fs::write(common.join("de.toml"), "greeting = \"Hallo\"\n").unwrap();
        let outcome = run(&service, true).expect("a fresh --web");
        assert_eq!(outcome.untranslated, ["de"], "named in the Next output");
        let locales = dir.path().join("crates/i18n/locales/pages/auth");
        assert_eq!(
            std::fs::read_to_string(locales.join("de.toml")).unwrap(),
            format!("{UNTRANSLATED}{LOCALE_EN}")
        );
        assert!(locales.join("en.toml").is_file());
        assert!(
            !locales.join("hr.toml").exists(),
            "no locale the product does not have, which would break every other directory's set"
        );
    }

    #[test]
    fn the_example_service_takes_the_web_too() {
        // `services/api`'s shape (the pool cloned into register_services, probes taking it).
        let real = crate::repo::root().join("services/api");
        if !real.join("src/startup.rs").is_file() {
            return;
        }
        let manifest = std::fs::read_to_string(real.join("Cargo.toml")).expect("Cargo.toml");
        if manifest.contains("oidc") || manifest.contains("accounts") {
            return;
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        crate::api::fixtures::copy_rendered(
            &real,
            &dir.path().join("services/api"),
            &crate::scaffold::Sentinels::new("api"),
        );
        give_the_workspace(dir.path());
        give_the_translations(dir.path());
        let service = Service {
            root: dir.path().to_path_buf(),
            dir: dir.path().join("services/api"),
            name: "api".to_owned(),
        };
        run(&service, true).expect("the example service takes --web");
        let startup = std::fs::read_to_string(service.src("startup.rs")).expect("startup.rs");
        assert!(
            startup.contains("crate::auth::web::routes(&accounts, db.clone())"),
            "{startup}"
        );
        assert!(startup.contains(".merge(auth_web)"), "{startup}");
    }

    #[test]
    fn a_no_service_pruned_workspace_becomes_the_issuer_with_and_without_web() {
        if skip_without_template() {
            return;
        }
        for web in [false, true] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            std::fs::write(
                dir.path().join("Cargo.toml"),
                crate::api::fixtures::no_service_product_root_manifest(),
            )
            .expect("write pruned Cargo.toml");
            std::fs::copy(
                crate::repo::root().join("versions.toml"),
                dir.path().join("versions.toml"),
            )
            .expect("copy versions.toml");
            let service = scaffolded_service(dir.path());
            crate::api::database::convert(&service).expect("add-database on pruned workspace");
            if web {
                give_the_translations(dir.path());
            }

            let before = std::fs::read_to_string(dir.path().join("Cargo.toml")).expect("before");
            assert!(
                !before.contains("hyper-rustls")
                    && !before.contains("jsonwebtoken")
                    && !before.contains("argon2"),
                "fixture must start pruned before add-auth-accounts: {before}"
            );

            let outcome = run(&service, web).unwrap_or_else(|error| {
                panic!("web={web}: add-auth-accounts on pruned workspace failed: {error:#}")
            });
            assert!(outcome.crates.oidc && outcome.crates.accounts);

            let root = std::fs::read_to_string(dir.path().join("Cargo.toml")).expect("after");
            let parsed: toml::Value = toml::from_str(&root).expect("manifest still parses");
            let deps = &parsed["workspace"]["dependencies"];
            for name in [
                "sea-orm",
                "sea-orm-migration",
                "rustls",
                "webpki-roots",
                "hyper",
                "hyper-rustls",
                "hyper-util",
                "http-body-util",
                "url",
                "base64",
                "jsonwebtoken",
                "argon2",
                "governor",
                "lettre",
            ] {
                assert!(
                    deps.get(name).is_some(),
                    "web={web}: {name} missing after add-auth-accounts:\n{root}"
                );
            }
            for name in ["argon2", "blake2"] {
                assert_eq!(
                    parsed["profile"]["dev"]["package"][name]["opt-level"].as_integer(),
                    Some(3)
                );
            }
        }
    }

    #[test]
    fn an_existing_oidc_crate_still_restores_missing_accounts_shared_entries_only() {
        if skip_without_template() {
            return;
        }
        // Product already had `crates/oidc` (say from before `--web` added `base64` to it), so
        // `oidc_present` is true and only `crates/accounts` is written. `accounts` inherits
        // `base64` and `rustls` from the shared HTTPS block, not `url` or `hyper`: only what
        // `accounts` actually needs may be restored.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        std::fs::create_dir_all(dir.path().join("crates/oidc")).expect("mkdir");
        std::fs::write(
            dir.path().join("crates/oidc/Cargo.toml"),
            "# pre-existing oidc crate\n",
        )
        .expect("write");
        let root_path = dir.path().join("Cargo.toml");
        let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(&root_path)
            .expect("read")
            .parse()
            .expect("parse");
        let deps = doc["workspace"]["dependencies"]
            .as_table_mut()
            .expect("deps");
        deps.remove("base64");
        deps.remove("url");
        std::fs::write(&root_path, doc.to_string()).expect("write");

        let outcome = convert(&service, STAMP).expect("converts");
        assert!(!outcome.crates.oidc && outcome.crates.accounts);

        let root = std::fs::read_to_string(&root_path).expect("after");
        let parsed: toml::Value = toml::from_str(&root).expect("parses");
        let deps = &parsed["workspace"]["dependencies"];
        for name in ["argon2", "governor", "lettre", "base64", "jsonwebtoken"] {
            assert!(deps.get(name).is_some(), "{name} was not restored: {root}");
        }
        assert!(
            deps.get("url").is_none(),
            "accounts does not inherit `url` and must not inject it: {root}"
        );
    }

    #[test]
    fn the_service_base64_dev_dependency_inherits_an_entry_that_exists() {
        if skip_without_template() {
            return;
        }
        // Both crates already there, so neither crate block runs, and a workspace without
        // `base64`: the service's own `base64.workspace = true` must still find its entry, the
        // shared fixture's line, or the product stops loading at its first build.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let service = service_with_database(dir.path());
        give_the_workspace(dir.path());
        for name in ["oidc", "accounts"] {
            std::fs::create_dir_all(dir.path().join(format!("crates/{name}"))).expect("mkdir");
            std::fs::write(
                dir.path().join(format!("crates/{name}/Cargo.toml")),
                format!("# pre-existing {name} crate\n"),
            )
            .expect("write");
        }
        let root_path = dir.path().join("Cargo.toml");
        let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(&root_path)
            .expect("read")
            .parse()
            .expect("parse");
        doc["workspace"]["dependencies"]
            .as_table_mut()
            .expect("deps")
            .remove("base64");
        std::fs::write(&root_path, doc.to_string()).expect("write");

        let outcome = convert(&service, STAMP).expect("converts");
        assert!(!outcome.crates.oidc && !outcome.crates.accounts);

        let root: toml::Value =
            toml::from_str(&std::fs::read_to_string(&root_path).expect("after")).expect("parses");
        let shared: toml::Table =
            toml::from_str(auth::SHARED_HTTPS_DEPENDENCIES).expect("embedded block parses");
        assert_eq!(
            root["workspace"]["dependencies"].get("base64"),
            shared.get("base64"),
            "base64 was not restored from the shared fixture"
        );
        let manifest: toml::Value = toml::from_str(
            &std::fs::read_to_string(service.dir.join("Cargo.toml")).expect("service manifest"),
        )
        .expect("service manifest parses");
        assert_eq!(
            manifest["dev-dependencies"]["base64"]["workspace"].as_bool(),
            Some(true),
            "the service's base64 dev-dependency carries its own version"
        );
    }

    #[test]
    fn every_dependency_a_no_service_product_prunes_is_provided() {
        if skip_without_template() {
            return;
        }
        let surviving = crate::api::fixtures::no_service_surviving_dependencies();
        let needs: std::collections::BTreeSet<String> =
            auth::inherited_dependencies(manifest_of(ACCOUNTS_FILES).expect("accounts manifest"))
                .expect("accounts needs")
                .into_iter()
                .collect();
        let mut provided = std::collections::BTreeSet::new();
        for raw in [
            WORKSPACE_DEPENDENCIES,
            auth::SHARED_HTTPS_DEPENDENCIES,
            auth::WORKSPACE_DEPENDENCIES,
        ] {
            let table: toml::Table = toml::from_str(raw).expect("embedded block parses");
            provided.extend(table.into_iter().map(|(key, _)| key));
        }
        let unprovided: Vec<&String> = needs
            .iter()
            .filter(|name| !surviving.contains(*name) && !provided.contains(*name))
            .collect();
        assert!(
            unprovided.is_empty(),
            "crates/accounts inherits workspace dependencies that a --no-service product prunes \
             and no auth fixture provides: {unprovided:?}"
        );
    }
}
