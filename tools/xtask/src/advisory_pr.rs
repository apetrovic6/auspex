//! The half of the advisory bump that touches the forge.
//!
//! The bump itself is [`crate::deny`] with `--fix`: it runs in the checkout, rewrites `Cargo.lock`
//! in place, and leaves a record of what it did at [`crate::deny::ARTEFACT`]. This reads that
//! record and turns it into a branch and a pull request.
//!
//! Both files are read from where `deny --fix` wrote them, and there is no way to point it
//! elsewhere. It had one for a while, when this lived beside a pipeline that ran the bump inside
//! a container and had to hand the result out to the checkout the forge made; that pipeline is
//! gone, and with it the only caller that needed a second spelling of the paths. One path per
//! file, written down once in [`crate::deny`], is the whole interface.
//!
//! # What this is not
//!
//! **It does not merge, and nothing that calls it merges.** ADR 0023 settled that: the automation
//! opens, a person closes. The reason is in the bump report this carries into the pull request
//! body — the advisories gate is the only check that has run against the new lockfile, and a
//! semver-compatible `cargo update` can still break a build or a test. Everything the push
//! pipeline runs will run on the pull request once the forge lets it — the bot is a contributor
//! from a fork with read access, so its runs can wait for a person to approve them — and that is
//! the check that has not happened yet.
//!
//! It is also the only step in the nightly that holds a credential, which is why it is a step of
//! its own: `just deny --fix` — the bump, on a laptop or on the runner — never sees
//! `ADVISORY_PR_TOKEN`, and publishing is a deliberate second act.
//!
//! # Where it writes: the bot's fork, never the base repository
//!
//! The branch is pushed to the token owner's fork, `{server}/{login}/{repo}`, and the pull request
//! is opened on the base repository with `head = "{login}:{branch}"` — the shape every outside
//! contributor's pull request has (RT-122, amending ADR 0023). The bot needs only *read* on the
//! base. That is the point: the homelab's trusted-CI dispatcher hands a `master` run its upload
//! credentials only when no account outside its trust list can write to the repository, and a bot
//! with write access just to push one branch a night was enough to make every run untrusted.
//!
//! `{login}` is asked of the forge (`GET /api/v1/user`), not read from `GITHUB_ACTOR`: in a
//! scheduled run that variable names whoever the job runs as, not the account the token belongs
//! to, and the fork is the token's. The fork is checked before anything is committed
//! ([`fork_problem`]), because a missing one is a setup step nobody has done yet, and the nightly
//! must say so rather than fail at the push with the forge's less helpful words.
//!
//! The pull request is then marked editable by maintainers ([`Forge::allow_maintainer_edit`]). On
//! the base repository a maintainer could push to the bump branch; on the bot's fork only that flag
//! lets them, and the body asks them to push to it when the snapshot refresh failed.
//!
//! # Why `curl` rather than an HTTP client
//!
//! A handful of calls a night — who the token is, the fork, the forge's page size, the open pull
//! requests, the create and the maintainer-edit flag — and a subprocess each. `xtask` is the tool
//! every gate and every dev shell builds, and ADR 0022 relies on `cargo xtask check` being
//! sub-second and offline; an HTTP stack and an async runtime in its dependency graph would be
//! paid on every one of those builds to serve a command that runs once a night. `deny.rs` already
//! shells out to `cargo deny` for the same reason. `curl` is a dev-shell package
//! (`nix/tooling.nix`) rather than a host assumption: a runner's PATH has nix, devenv, git, bash,
//! coreutils, cargo and cacert, and nothing else.
//!
//! The token never reaches argv, which is the property `forge.rs` had and a naive port would
//! lose. `curl -H 'Authorization: token …'` or `-u user:token` puts it in the process's command
//! line, where `ps` and anything else on the runner can read it, and curl echoes it back in some
//! error paths. `-K <file>` reads options — including `header =` — from a file instead, so the
//! token stays in this process's memory and in one 0600 file that is deleted on the way out. The
//! same reasoning as the `GIT_ASKPASS` script below, applied to the other half of the round trip.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::deny::BumpArtefact;

/// The pull request's title shows at most this many advisory ids.
///
/// A cap because the forge limits a title — 255 characters in the forge this repository runs on —
/// and a nightly that clears thirty advisories would otherwise fail at the one call a human cannot
/// retry without noticing. The body carries every id unconditionally, and [`Forge::already_open`]
/// reads both.
const TITLE_IDS: usize = 4;

/// The template's committed copy of the archetype products' manifests and locks, which
/// `ci-archetypes` builds its dependency layer from (RT-93). A bump of a crate those products use
/// changes their locks, so the copy goes stale with it: the stage then compiles what moved itself,
/// slower and never wrong, until somebody runs `just refresh-archetypes-deps`. The bump is the one
/// change that knows it just did that, so in the template it refreshes the copy too.
///
/// A product has neither the directory nor the recipe: `cli new` drops `tools/cli` with everything
/// in it and strips the template-only recipes. [`archetypes_snapshot_here`] is the gate, and a
/// product's run is exactly what it was before.
const ARCHETYPES_SNAPSHOT: &str = "tools/cli/archetypes-deps";

/// How long the refresh may take before the bump goes ahead without it. It is a Nix build of the
/// generators over the template's bottom dependency layer: minutes where that layer is a cache
/// hit, and a full dependency build on a 2-CPU runner where it is not.
const REFRESH_TIMEOUT_SECS: &str = "3600";

/// How long `timeout` waits after its SIGTERM before it sends SIGKILL. Without it a refresh that
/// ignores or traps TERM (nothing under `just` does today) runs past [`REFRESH_TIMEOUT_SECS`]
/// until the job's own limit kills the step, before the commit and the push: the lock pull
/// request the bound exists to protect would be lost. Measured: `timeout 2` over a shell that
/// traps TERM exits 124 after the child's own 6 s; `timeout -k 1 2` exits 137 after 3 s.
///
/// `timeout` signals its process group, but it sends the KILL only while its direct child is
/// still alive. The bound covers the whole tree because that child is `just`, which waits for its
/// recipe: a grandchild that traps TERM keeps `just` alive until the KILL reaches the group
/// (measured with just 1.58: 137 after 3 s, the grandchild never finished). A direct child that
/// exited on TERM and left such a grandchild behind would get 124 and an orphan.
const REFRESH_KILL_AFTER_SECS: &str = "60";

/// How many open pull requests the dedupe reads before it gives up and refuses to publish.
///
/// Not a search: the forge's pull-request query has no reliable filter for "body contains this
/// string", so the dedupe reads the open list a page at a time until a short page ends it
/// ([`find_open_pull`]). This bounds that walk. It used to be a single page of a `limit` the
/// forge never honoured: it caps `limit` at its `MAX_RESPONSE_ITEMS`, 50 by default and on the
/// forge this runs on, so "100" was really 50, and a bump past it was one the dedupe could not
/// see.
///
/// **Past the bound the run fails, rather than reading on or guessing.** A miss is not a harmless
/// duplicate any more: the push that follows a miss is forced ([`push`]), and on a missed *open*
/// pull request it rewrites that pull request's branch, maintainers' commits included. A
/// repository with this many open pull requests has a problem a person should look at first.
const MAX_OPEN_PULLS: usize = 1000;

/// The bump, the branch, and the pull request.
///
/// Returns once the pull request exists. Every failure is a loud one, with the forge's own answer
/// in it, because the alternative — a scheduled job that exits 0 having opened nothing — is the
/// failure mode ADR 0023 names as the one to design against.
pub fn run() -> Result<()> {
    // Where `deny --fix` wrote, and the only spelling of either path: the artefact constant is
    // `deny.rs`'s own, and the lockfile is the checkout's, which is the file the bump rewrote.
    let artefact = Path::new(crate::deny::ARTEFACT);
    let lockfile = Path::new("Cargo.lock");

    let text = match fs::read_to_string(artefact) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // Either the fix run found the gate already green, or it never ran at all. Both mean
            // there is nothing to open, and neither is this step's failure to report as one.
            println!(
                "nothing to open: {} is not there, so `cargo xtask deny --fix` wrote no bump",
                artefact.display()
            );
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", artefact.display()));
        }
    };
    let artefact: BumpArtefact =
        serde_json::from_str(&text).with_context(|| format!("parse {}", artefact.display()))?;

    if !artefact.lockfile_changed {
        println!(
            "nothing to open: the updates ran and left Cargo.lock byte-identical, so there is no change to review"
        );
        return Ok(());
    }

    let lock = fs::read_to_string(lockfile).with_context(|| {
        format!(
            "read {}: the artefact says the lockfile moved, and this cannot open a pull request \
             without the file that moved",
            lockfile.display()
        )
    })?;

    let forge = Forge::from_env()?;

    // The setup, checked whenever there is a bump at all and before anything costs time or makes
    // a branch: who the token is, that its fork is there, and that the checkout can push to it.
    // Before the dedupe as well: a broken setup then fails on a night whose pull request is already
    // open, instead of going unnoticed until the night one is not.
    let login = forge.whoami()?;
    forge.check_fork(&login)?;
    ensure_full_history(Path::new("."))?;

    if let Some(existing) = forge.already_open(&artefact.advisories)? {
        println!(
            "nothing to open: {} already covers {} — {}",
            existing.title,
            artefact.advisories.join(", "),
            existing.html_url
        );
        if needs_maintainer_edit(&existing, &login, &forge.repo) {
            println!(
                "it is not editable by maintainers yet, so this asks again (an earlier night's \
                 PATCH did not land)"
            );
            forge
                .allow_maintainer_edit(existing.number)
                .with_context(|| {
                    format!(
                        "the pull request {} is open, but maintainers cannot push to its branch",
                        existing.html_url
                    )
                })?;
        }
        return Ok(());
    }

    // After the dedupe, so a bump that is already open costs no refresh; before the commit, which
    // takes the snapshot with it when it moved.
    refresh_then_publish(
        archetypes_snapshot_here(Path::new(".")),
        run_refresh,
        snapshot_moved,
        |snapshot| {
            let branch = branch_name(&artefact);
            println!(
                "opening a pull request for {}",
                artefact.advisories.join(", ")
            );
            commit(&branch, &lock, &artefact, snapshot, &login)?;
            push(&forge, &login, &branch)?;
            let opened = forge.open_pull_request(&pull_request_payload(
                &forge.base,
                &login,
                &branch,
                &title(&artefact),
                &body(&artefact, snapshot),
            ))?;
            // After the pull request exists, and loud: a failure here leaves a pull request
            // nobody but the bot can push to, which is worth a red nightly, not a quiet one.
            forge.allow_maintainer_edit(opened.number).with_context(|| {
                format!(
                    "the pull request {} is open, but maintainers cannot push to its branch",
                    opened.html_url
                )
            })
        },
    )
}

/// Refresh the snapshot, then publish the bump whatever the refresh did.
///
/// The refresh is never an error here: the advisory fix is the point of the run, and a refresh
/// that fails is said in the body instead. `publish` is a parameter so that this ordering, the
/// part that keeps a failed refresh from costing the pull request, is what the tests run, not a
/// property read off [`run`].
fn refresh_then_publish(
    present: bool,
    refresh: impl FnOnce() -> Result<()>,
    moved: impl FnOnce() -> Result<bool>,
    publish: impl FnOnce(&Snapshot) -> Result<()>,
) -> Result<()> {
    let snapshot = refresh_snapshot(present, refresh, moved);
    if let Snapshot::Failed(reason) = &snapshot {
        println!(
            "note: the archetypes snapshot was not refreshed, and the pull request says so: {reason}"
        );
    }
    publish(&snapshot)
}

/// What a run did about the template's archetypes snapshot ([`ARCHETYPES_SNAPSHOT`]).
#[derive(Debug, PartialEq, Eq)]
enum Snapshot {
    /// A product, or a tree without the snapshot: nothing was run, and nothing changes.
    NotHere,
    /// Refreshed against the bumped lock, and nothing in it moved.
    Unchanged,
    /// Refreshed, and it moved: it is committed with the lock.
    Refreshed,
    /// The refresh failed. The lock is committed alone, and the body says the snapshot is stale.
    Failed(String),
}

/// Whether this tree is one that carries the archetypes snapshot: the template, never a product.
///
/// Both halves, because each is the other's safety: a product never runs a template-only recipe
/// even if a stray directory of that name turned up in it, and a template without the directory
/// has nothing to refresh.
fn archetypes_snapshot_here(root: &Path) -> bool {
    !crate::repo::is_product(root) && root.join(ARCHETYPES_SNAPSHOT).is_dir()
}

/// Refresh the snapshot when there is one, and report what that did, without ever failing.
///
/// The two effects are parameters so that the decision, which is what the tests pin, runs without a
/// Nix build or a git repository.
fn refresh_snapshot(
    present: bool,
    refresh: impl FnOnce() -> Result<()>,
    moved: impl FnOnce() -> Result<bool>,
) -> Snapshot {
    if !present {
        return Snapshot::NotHere;
    }
    if let Err(error) = refresh() {
        return Snapshot::Failed(format!("{error:#}"));
    }
    match moved() {
        Ok(true) => Snapshot::Refreshed,
        Ok(false) => Snapshot::Unchanged,
        Err(error) => Snapshot::Failed(format!("{error:#}")),
    }
}

/// `just refresh-archetypes-deps`, bounded by [`REFRESH_TIMEOUT_SECS`] and, for a child that
/// ignores the SIGTERM, by [`REFRESH_KILL_AFTER_SECS`] more. Its output goes to the job's log as it
/// runs.
fn run_refresh() -> Result<()> {
    let status = refresh_command()
        .status()
        .context("`just refresh-archetypes-deps` could not be run — is just in the dev shell?")?;
    if !status.success() {
        bail!(
            "`just refresh-archetypes-deps` exited {} (124 is the {REFRESH_TIMEOUT_SECS} s \
             timeout, 137 the kill {REFRESH_KILL_AFTER_SECS} s after it)",
            status.code().unwrap_or(1)
        );
    }
    Ok(())
}

/// The refresh's command, built apart from running it so that a test can read what it carries.
///
/// Without `ADVISORY_PR_TOKEN`: this step holds the one credential in the nightly so that nothing
/// but the push and the API calls ever sees it, and a Nix build of generators is neither.
fn refresh_command() -> Command {
    let mut command = Command::new("timeout");
    command
        .args([
            "-k",
            REFRESH_KILL_AFTER_SECS,
            REFRESH_TIMEOUT_SECS,
            "just",
            "refresh-archetypes-deps",
        ])
        .env_remove("ADVISORY_PR_TOKEN");
    command
}

/// Whether the refresh changed anything under [`ARCHETYPES_SNAPSHOT`], by git's account.
fn snapshot_moved() -> Result<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain", "--", ARCHETYPES_SNAPSHOT])
        .output()
        .context("`git status` could not be run — is git in the dev shell?")?;
    if !output.status.success() {
        bail!(
            "`git status -- {ARCHETYPES_SNAPSHOT}` exited {}: {}",
            output.status.code().unwrap_or(1),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(!output.stdout.is_empty())
}

/// What the commit stages: the lockfile, and the snapshot when the refresh moved it.
fn staged_paths(snapshot: &Snapshot) -> Vec<&'static str> {
    match snapshot {
        Snapshot::Refreshed => vec!["Cargo.lock", ARCHETYPES_SNAPSHOT],
        Snapshot::NotHere | Snapshot::Unchanged | Snapshot::Failed(_) => vec!["Cargo.lock"],
    }
}

/// The part of the body about the snapshot, empty where there is nothing to say.
fn snapshot_note(snapshot: &Snapshot) -> String {
    match snapshot {
        Snapshot::NotHere | Snapshot::Unchanged => String::new(),
        Snapshot::Refreshed => format!(
            "## The archetypes snapshot\n\n\
             The bump reaches the products `check-archetypes` generates, so this also commits \
             `{ARCHETYPES_SNAPSHOT}` as `just refresh-archetypes-deps` rewrote it against the new \
             lockfile. `ci-archetypes` builds its dependency layer from it.\n\n"
        ),
        Snapshot::Failed(reason) => format!(
            "## The archetypes snapshot is stale\n\n\
             `just refresh-archetypes-deps` failed on the runner, so this commits the lockfile \
             alone:\n\n```text\n{}\n```\n\n\
             Nothing is wrong because of it: `ci-archetypes` warns that `{ARCHETYPES_SNAPSHOT}` is \
             stale and compiles what moved itself, which is slower. Run \
             `just refresh-archetypes-deps` on this branch and push the result, or refresh after \
             merging.\n\n",
            clipped(reason, 2000)
        ),
    }
}

/// The forge this step publishes to, from what the workflow provides.
///
/// Every field is a variable a Forgejo job already sets, except the token, which is the repository
/// secret `ADVISORY_PR_TOKEN` mapped into the step's `env:`. Absent means this is not a forge run —
/// a laptop, where the bump is real and the publishing is not — and that is said as an error rather
/// than skipped, because a scheduled job that quietly opens nothing is the failure this whole
/// design exists to avoid.
///
/// There is no account name here. The account is the token's, and [`Forge::whoami`] asks the forge
/// for it; `GITHUB_ACTOR`, which this once read as a label, is the job's actor, not the bot.
struct Forge {
    server: String,
    /// The base repository: where the pull request is opened and where the dedupe reads.
    owner: String,
    /// The base repository's name, and the fork's — a fork keeps its parent's name unless someone
    /// renames it, and [`fork_problem`] is what says so if someone did.
    repo: String,
    token: String,
    /// The branch the schedule fired on, which for a scheduled or dispatched run is the
    /// repository's default branch. The bump branches from the checkout made of it.
    base: String,
}

impl Forge {
    fn from_env() -> Result<Self> {
        let variable = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .with_context(|| format!("{name} is not set"))
        };
        let server = variable("GITHUB_SERVER_URL")?;
        let repository = variable("GITHUB_REPOSITORY")?;
        let (owner, repo) = repository.split_once('/').with_context(|| {
            format!("GITHUB_REPOSITORY is {repository:?}, which is not `owner/repo`")
        })?;
        let token = variable("ADVISORY_PR_TOKEN").context(
            "nothing is published. The bump itself is in Cargo.lock and its record under \
             target/, and publishing it needs ADVISORY_PR_TOKEN — a repository secret with \
             `write:repository` and `read:user`, mapped into the step's `env:`",
        )?;
        Ok(Self {
            server,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            token,
            base: variable("GITHUB_REF_NAME")?,
        })
    }

    fn api_root(&self) -> String {
        format!("{}/api/v1", self.server.trim_end_matches('/'))
    }

    /// An endpoint of the *base* repository: the dedupe and the pull request itself.
    fn api(&self, path: &str) -> String {
        format!(
            "{}/repos/{}/{}{path}",
            self.api_root(),
            self.owner,
            self.repo
        )
    }

    /// Where the branch is pushed: the token owner's fork, never the base repository. The base
    /// is where the bot has only read, which is the whole of RT-122.
    fn fork_git_url(&self, login: &str) -> String {
        format!(
            "{}/{login}/{}.git",
            self.server.trim_end_matches('/'),
            self.repo
        )
    }

    /// The account the token belongs to, asked of the forge.
    ///
    /// `GET /api/v1/user` sits under the forge's *user* scope category, not the repository one
    /// (Forgejo 15, `routers/api/v1/api.go`: the `/user` group is wrapped in
    /// `tokenRequiresScopes(AccessTokenScopeCategoryUser)`), so the token needs `read:user` on top
    /// of `write:repository`. Without it the answer is a 403 naming `[read:user]`, which the
    /// error carries.
    fn whoami(&self) -> Result<String> {
        let text = self.get(
            &format!("{}/user", self.api_root()),
            "asking the forge whose token ADVISORY_PR_TOKEN is (`GET /api/v1/user`, which needs \
             the `read:user` scope)",
        )?;
        parse_login(&text)
    }

    /// Is the token owner's fork there, and is it a fork of *this* repository?
    ///
    /// Asked with the token rather than anonymously because a private base has a private fork.
    /// The verdict is [`fork_problem`], a function of the answer, so that it is tested without a
    /// forge.
    fn check_fork(&self, login: &str) -> Result<()> {
        let url = format!("{}/repos/{login}/{}", self.api_root(), self.repo);
        let (status, body) = self.curl_status("looking up the bot's fork", &["--get", &url])?;
        match fork_problem(self, login, status, &body) {
            None => Ok(()),
            Some(problem) => bail!("nothing is published: {problem}"),
        }
    }

    /// Is one of this repository's *open* pull requests already about exactly this set of
    /// advisories?
    ///
    /// The key is the advisory ids and not a branch name, which ADR 0023 measured rather than
    /// assumed: a pull request created by pushing to `refs/for/master` has its head at
    /// `refs/pull/<n>/head`, separate from whatever branch was pushed, and #53, #54 and #55 each
    /// kept their branch after merging. Branch existence is therefore not a usable "already
    /// handled" signal, and anything keyed on it would open a second pull request every night.
    ///
    /// **Open, and not `state=all`, which is the part worth stating because it has a consequence.**
    /// The question ADR 0023 asks is whether an advisory is *in flight*, and the open list answers
    /// it directly. A pull request closed without merging is not an advisory that stopped existing:
    /// the vulnerable version is still in the lock, so the next run reports the same ids and opens
    /// the same pull request again. That is the behaviour to want. The alternative — treating a
    /// closed pull request as handled — makes the nightly green with a live vulnerability and no
    /// open pull request, which is the silent failure this whole line of tickets exists to close.
    /// Closing is a human saying "not this bump"; it is not a human saying "no vulnerability".
    ///
    /// Every id has to be in one pull request rather than spread across several: the bump on this
    /// branch clears the whole set, and a pull request covering half of it is not the same change.
    ///
    /// Authenticated, although ADR 0023 measured that this read answers 200 with no credential at
    /// all. It is authenticated because the same token is already in hand and a private repository
    /// would not answer otherwise, and because a dedupe that silently sees an empty list is a
    /// dedupe that opens a duplicate every night.
    fn already_open(&self, advisories: &[String]) -> Result<Option<Pull>> {
        let page_size = self.page_size()?;
        find_open_pull(advisories, page_size, |page| {
            let url = format!(
                "{}?state=open&limit={page_size}&page={page}",
                self.api("/pulls")
            );
            let text = self.get(&url, "listing open pull requests")?;
            serde_json::from_str(&text)
                .context("the forge's pull-request list is not the shape this reads")
        })
    }

    /// How many items the forge puts on a page: its `MAX_RESPONSE_ITEMS`, asked rather than
    /// assumed, because "a page shorter than this is the last one" is only true of the real
    /// number. `GET /api/v1/settings/api` is in the forge's miscellaneous group, which needs no
    /// scope.
    fn page_size(&self) -> Result<usize> {
        #[derive(Deserialize)]
        struct ApiSettings {
            max_response_items: usize,
        }
        let text = self.get(
            &format!("{}/settings/api", self.api_root()),
            "asking the forge for its page size",
        )?;
        let settings: ApiSettings = serde_json::from_str(&text)
            .context("the forge's API settings are not the shape this reads")?;
        if settings.max_response_items == 0 {
            bail!("the forge says it returns 0 items per page; the dedupe cannot read the list");
        }
        Ok(settings.max_response_items)
    }

    /// Create the pull request on the base repository from [`pull_request_payload`].
    fn open_pull_request(&self, payload: &serde_json::Value) -> Result<Opened> {
        let text = self.send_json(
            "POST",
            &self.api("/pulls"),
            &payload.to_string(),
            "opening the pull request",
        )?;
        let opened = parse_opened(&text)?;
        println!("opened: {}", opened.html_url);
        Ok(opened)
    }

    /// Let the base repository's maintainers push to the bump branch on the bot's fork.
    ///
    /// The create call cannot set this — Forgejo 15's `CreatePullRequestOption` has no such
    /// field, and the column defaults to false — so it is a second call, `PATCH
    /// /repos/{owner}/{repo}/pulls/{index}`, which `SetAllowEdits` allows the poster when it can
    /// write the head repository: the bot, on its own fork. Repository scope, `write:repository`.
    ///
    /// Without it, nobody but the bot can push to the branch, and the fixes a reviewer is most
    /// likely to need — the snapshot refresh the body asks for, a build a semver-compatible bump
    /// broke — would each need a second pull request. That is why a failure here fails the run.
    fn allow_maintainer_edit(&self, number: u64) -> Result<()> {
        self.send_json(
            "PATCH",
            &self.api(&format!("/pulls/{number}")),
            &serde_json::json!({ "allow_maintainer_edit": true }).to_string(),
            "letting maintainers push to the pull request's branch",
        )?;
        Ok(())
    }

    /// One authenticated `GET`, and the forge's own words when it says no.
    fn get(&self, url: &str, what: &str) -> Result<String> {
        self.curl(what, &["--get", url])
    }

    /// One authenticated `POST` or `PATCH` of a JSON body.
    ///
    /// The body goes in a file rather than in `--data`, for the reason the token does: argv is
    /// world-readable on the runner through `/proc`, and a body this size would also brush the
    /// `ARG_MAX` a very long bump report could reach.
    fn send_json(&self, method: &str, url: &str, payload: &str, what: &str) -> Result<String> {
        let scratch = Scratch::new()?;
        let body_path = scratch.dir.join("payload.json");
        fs::write(&body_path, payload).context("write the request body to a temporary file")?;
        let path = body_path.display().to_string();
        self.curl(
            what,
            &[
                "--request",
                method,
                "--header",
                "Content-Type: application/json",
                "--data",
                &format!("@{path}"),
                url,
            ],
        )
    }

    /// [`Forge::curl_status`], with any non-2xx answer an error.
    fn curl(&self, what: &str, args: &[&str]) -> Result<String> {
        let (status, body) = self.curl_status(what, args)?;
        if !(200..300).contains(&status) {
            bail!("{what}: {status} — {}", clipped(&body, 2000));
        }
        Ok(body)
    }

    /// Run curl, and return the HTTP status with the body.
    ///
    /// Through [`Forge::curl`], a non-2xx is a failure that names the status and the body: `401` is
    /// what an expired or revoked token looks like, and ADR 0023 requires that to be loud rather
    /// than a nightly that quietly opened nothing. `403` naming a scope and `could not find … in
    /// the head repository` are the other two that will actually happen here, and neither is worth
    /// guessing at from a status code. The fork lookup calls this directly, because there a `404`
    /// is an answer with its own message rather than a failure of the call.
    ///
    /// `-w '%{http_code}'` with the body written to a file is how one call yields both: curl's
    /// exit status covers transport, not the HTTP answer, and `--fail` would discard the very body
    /// that says what went wrong.
    fn curl_status(&self, what: &str, args: &[&str]) -> Result<(u16, String)> {
        let scratch = Scratch::new()?;
        let config = scratch.dir.join("curlrc");
        fs::write(&config, self.curl_config()).context("write curl's configuration")?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))
            .context("make curl's configuration unreadable to anyone else")?;

        let body_path = scratch.dir.join("body");
        let config_path = config.display().to_string();
        let body_arg = body_path.display().to_string();

        let mut command = Command::new("curl");
        command
            // Silent but not quiet: `-s` drops the progress meter, `-S` keeps the error line, so
            // a DNS failure or a refused connection is still reported.
            .args(["--silent", "--show-error"])
            .args(["--config", &config_path])
            .args(["--output", &body_arg])
            .args(["--write-out", "%{http_code}"])
            .args(args);

        let output = command
            .output()
            .context("`curl` could not be run — it is a dev-shell package (nix/tooling.nix)")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "{what}: curl exited {} — {}",
                output.status.code().unwrap_or(1),
                stderr.trim()
            );
        }
        let status: u16 = stdout.trim().parse().with_context(|| {
            format!("{what}: curl printed {stdout:?} where an HTTP status was expected")
        })?;
        let body = fs::read_to_string(&body_path)
            .with_context(|| format!("{what}: curl wrote no response body"))?;
        Ok((status, body))
    }

    /// curl's `-K` file: the credential, and nothing else.
    ///
    /// The forge's token header rather than basic auth, because basic auth wants a username and
    /// the first call ([`Forge::whoami`]) is the one that finds out what it is. Forgejo ignores the
    /// username when the password is a token (`services/auth/method/basic.go`), so any name would
    /// have worked, and a field that looks like an identity and is not one is the kind of thing a
    /// later change trusts. `Authorization: token` names nobody.
    ///
    /// Quoted the way curl's config parser wants — a value in double quotes, with `\` and `"`
    /// escaped — because a token is opaque and this is the one place its characters are
    /// interpreted rather than passed through.
    fn curl_config(&self) -> String {
        let escape = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "header = \"Authorization: token {}\"\n",
            escape(&self.token)
        )
    }
}

/// A temporary directory that removes itself.
///
/// Three of these exist per call at most, and each holds something that must not outlive it: the
/// curl configuration carries the token, and the request and response bodies carry the bump
/// report. `std::env::temp_dir()` rather than the workspace, because a runner's workspace survives
/// between runs of a job and nothing here should leave a file a later run can read.
///
/// **One directory per value, named by `tempfile`, not by the process id.** It was
/// `advisory-pr-<pid>`, and two of these are alive at once: [`Forge::send_json`] holds one for the
/// request body while the [`Forge::curl_status`] it calls makes another for the curl
/// configuration. Both were the same directory, so the inner one's `Drop` deleted the outer one's
/// files and the outer `Drop` printed "could not remove" on every pull request opened. A random
/// name created exclusively also stops a predictable path in a shared temp directory from being
/// claimed first by someone else.
///
/// 0700 from the `mkdir` itself (`Builder::permissions`, which `tempfile` passes to `DirBuilder`'s
/// mode), not a `chmod` after it: there is no moment where the directory exists with the umask's
/// mode, and no failed `chmod` that leaves a kept directory behind.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Result<Self> {
        // `keep`, because removal is this type's `Drop`, which says when it fails; `TempDir`'s own
        // would not.
        let dir = tempfile::Builder::new()
            .prefix("advisory-pr-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .context("create a private temporary directory")?
            .keep();
        Ok(Self { dir })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A failure to remove is worth a line and nothing more: the directory is 0700 in the
        // system temp directory, and the step's own outcome must not turn on cleanup.
        if let Err(error) = fs::remove_dir_all(&self.dir) {
            println!("note: could not remove {}: {error}", self.dir.display());
        }
    }
}

/// One pull request, as far as this file cares.
#[derive(Debug, Deserialize)]
struct Pull {
    title: String,
    /// Absent from the forge's list response for a pull request with no description.
    #[serde(default)]
    body: String,
    html_url: String,
    /// The index, for the maintainer-edit `PATCH` a dedupe hit may still owe
    /// ([`needs_maintainer_edit`]).
    #[serde(default)]
    number: u64,
    #[serde(default)]
    allow_maintainer_edit: bool,
    /// Where the branch lives. `repo` is null when the head repository was deleted.
    #[serde(default)]
    head: Option<PullHead>,
}

#[derive(Debug, Deserialize)]
struct PullHead {
    #[serde(default)]
    repo: Option<RepoName>,
}

/// Does this already-open pull request still owe the maintainer-edit flag?
///
/// The `PATCH` after the create is checked only on the night that opens the pull request. If it
/// failed that night (a 502, a timeout), every later night is a dedupe hit that exits green, and
/// nobody else can set the flag: `SetAllowEdits` refuses anyone but the poster. So a hit re-sends
/// it, but only for a pull request whose head is the bot's own fork, `{login}/{repo}`, compared
/// case-insensitively, because the forge compares names that way. A same-repository head from
/// before RT-122 is never patched: the bot has read on the base now, so the `PATCH` would 403
/// every night on a pull request it can no longer fix. Neither is anyone else's pull request that
/// happens to cover the set.
fn needs_maintainer_edit(pull: &Pull, login: &str, repo: &str) -> bool {
    let fork = format!("{login}/{repo}");
    !pull.allow_maintainer_edit
        && pull
            .head
            .as_ref()
            .and_then(|head| head.repo.as_ref())
            .is_some_and(|head| head.full_name.eq_ignore_ascii_case(&fork))
}

/// Does this pull request cover every advisory in the set?
///
/// Title and body together, because the title is capped ([`TITLE_IDS`]) and the body is not: a set
/// of six advisories is a pull request whose title names four of them, and a dedupe that read only
/// the title would open a duplicate every night for exactly the bumps most worth reviewing.
fn covers(pull: &Pull, advisories: &[String]) -> bool {
    let text = format!("{}\n{}", pull.title, pull.body);
    advisories.iter().all(|id| text.contains(id))
}

/// The `login` out of `GET /api/v1/user`'s answer.
fn parse_login(text: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct User {
        #[serde(default)]
        login: String,
    }
    let user: User = serde_json::from_str(text)
        .context("the forge's answer to `GET /api/v1/user` is not the shape this reads")?;
    if user.login.is_empty() {
        bail!(
            "the forge's answer to `GET /api/v1/user` names no login: {}",
            clipped(text, 500)
        );
    }
    Ok(user.login)
}

/// The pull request's `head`: the branch, on the fork.
///
/// One colon, owner first. Forgejo 15 splits `head` on `:` (`parseCompareInfo` in
/// `routers/api/v1/repo/pull.go`): one part is a branch of the base repository, two are
/// `<user>:<branch>`, and more is a 404. The user part names an *account*, not a repository: the
/// forge then takes that account's fork of the base, whatever it is called, which is why
/// [`fork_problem`] checks the fork's parent and not just that something answers at the URL the
/// push uses.
fn pull_head(login: &str, branch: &str) -> String {
    format!("{login}:{branch}")
}

/// The create call's body: the branch on the fork ([`pull_head`]) into `base` on this repository.
///
/// A function of its own, and the one [`run`] sends, so that the tests assert on what goes over
/// the wire rather than on a helper the wire might stop using.
fn pull_request_payload(
    base: &str,
    login: &str,
    branch: &str,
    title: &str,
    body: &str,
) -> serde_json::Value {
    serde_json::json!({
        "head": pull_head(login, branch),
        "base": base,
        "title": title,
        "body": body,
    })
}

/// What the create call answered, as far as the run needs it.
#[derive(Debug, Deserialize)]
struct Opened {
    /// The pull request's index, which the maintainer-edit `PATCH` addresses.
    number: u64,
    html_url: String,
}

/// The created pull request out of the forge's answer. Without a number there is no way to make
/// it editable, so that is an error naming what came back rather than a quiet half-success.
fn parse_opened(text: &str) -> Result<Opened> {
    serde_json::from_str(text).with_context(|| {
        format!(
            "the forge created a pull request and answered without the number and URL this needs: \
             {}",
            clipped(text, 500)
        )
    })
}

/// The open pull request that already covers this set, read a page at a time.
///
/// Pages are numbered from 1, each asked for at `page_size`, the forge's own maximum. A page
/// shorter than that is the last one. Past [`MAX_OPEN_PULLS`] this fails instead of answering
/// "none": the push after a "none" is forced, and a wrong one would rewrite an open pull request's
/// branch.
fn find_open_pull(
    advisories: &[String],
    page_size: usize,
    mut fetch: impl FnMut(usize) -> Result<Vec<Pull>>,
) -> Result<Option<Pull>> {
    let mut read = 0;
    let mut page = 0;
    loop {
        page += 1;
        let pulls = fetch(page)?;
        let count = pulls.len();
        if let Some(found) = pulls.into_iter().find(|pull| covers(pull, advisories)) {
            return Ok(Some(found));
        }
        read += count;
        if count < page_size {
            return Ok(None);
        }
        if read >= MAX_OPEN_PULLS {
            bail!(
                "nothing is published: the dedupe read {read} open pull requests and the list goes \
                 on. Past {MAX_OPEN_PULLS} it cannot say this set is not already open, and the \
                 push that follows a \"not open\" is forced — it would rewrite a missed pull \
                 request's branch"
            );
        }
    }
}

/// What the forge says about one repository, as far as the fork check cares.
#[derive(Debug, Deserialize)]
struct RepoInfo {
    #[serde(default)]
    fork: bool,
    #[serde(default)]
    parent: Option<RepoName>,
}

#[derive(Debug, Deserialize)]
struct RepoName {
    full_name: String,
}

/// Why the bot's fork cannot carry the branch, or `None` when it can.
///
/// The fork has to be there, and it has to be a fork of *this* repository. The second half is
/// not pedantry. The push goes to `{login}/{repo}` by name, and the forge reads the pull request's
/// head from `{login}`'s fork of the base by relationship ([`pull_head`]). A user has at most one
/// fork of a repository (Forgejo refuses a second: `ErrForkAlreadyExist`), so when the repository
/// at that name is that fork, the two are one repository. When it is a plain repository, or a fork
/// of something else, the push lands in one place and the forge looks in another, and the pull
/// request fails with "could not find … in the head repository", which names neither.
///
/// Case-insensitive, because the forge matches owner and repository names that way.
fn fork_problem(forge: &Forge, login: &str, status: u16, body: &str) -> Option<String> {
    let base = format!("{}/{}", forge.owner, forge.repo);
    let fork = format!("{login}/{}", forge.repo);
    let server = forge.server.trim_end_matches('/');
    let setup = format!(
        "The bot publishes from its own fork (ADR 0023, the RT-122 amendment). Once, as {login}: \
         fork {server}/{base} under the same name (the Fork button, or `POST \
         /api/v1/repos/{base}/forks` with {login}'s token), and give {login} read, not write, on \
         {base}."
    );
    if status == 404 {
        // The rename case is the one the setup line alone gets wrong: forking again fails with
        // "already exists" when {login} has a fork of the base under another name, or kept the
        // old name when the base was renamed after it.
        return Some(format!(
            "{fork} does not exist. {setup} If {login} already has a fork of {base} under another \
             name, rename that fork to {} instead.",
            forge.repo
        ));
    }
    if !(200..300).contains(&status) {
        return Some(format!(
            "looking up {fork} answered {status} — {}",
            clipped(body, 2000)
        ));
    }
    let info: RepoInfo = match serde_json::from_str(body) {
        Ok(info) => info,
        Err(error) => {
            return Some(format!(
                "the forge's answer about {fork} is not the shape this reads: {error}"
            ));
        }
    };
    let parent = info.parent.map(|parent| parent.full_name);
    match parent {
        Some(parent) if info.fork && parent.eq_ignore_ascii_case(&base) => None,
        Some(parent) if info.fork => Some(format!(
            "{fork} is a fork of {parent}, not of {base}: the push would land there while the \
             forge looks for the branch in {login}'s fork of {base}. {setup}"
        )),
        _ => Some(format!(
            "{fork} exists but is not a fork of {base}: the forge reads a pull request's head \
             from {login}'s fork of the base, so a branch pushed there can never be one. Rename or \
             delete it, then: {setup}"
        )),
    }
}

/// The branch, named for the set of advisories it clears.
///
/// The first id so the branch says what it is about, and a hash of the whole sorted set so it says
/// *which* set: two runs that clear a different set must not land on the same branch, and spelling
/// every id out makes a name as long as the list. The hash is FNV-1a rather than a dependency,
/// because this is a name and not a signature — nothing trusts it for anything else, and the dedupe
/// above deliberately does not look at it.
fn branch_name(artefact: &BumpArtefact) -> String {
    let mut sorted: Vec<&str> = artefact.advisories.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for id in &sorted {
        for byte in id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    let first = sorted.first().copied().unwrap_or("unknown");
    format!("chore/advisories-{first}-{hash:06x}")
}

fn title(artefact: &BumpArtefact) -> String {
    let shown: Vec<&str> = artefact
        .advisories
        .iter()
        .take(TITLE_IDS)
        .map(String::as_str)
        .collect();
    let rest = artefact.advisories.len() - shown.len();
    let out = format!("Advisory bump: {}", shown.join(", "));
    match rest {
        0 => out,
        more => format!("{out} and {more} more"),
    }
}

/// The pull request body.
///
/// Both halves of the gate's own words, verbatim out of the artefact: what it said about the old
/// lockfile, and what the bump did to it. Re-rendering either here would be a second renderer of a
/// report `deny.rs` already settled — and the one thing a reviewer of an automated lockfile change
/// needs is the diff's own account of what moved unasked.
fn body(artefact: &BumpArtefact, snapshot: &Snapshot) -> String {
    format!(
        "Automated dependency bump. `cargo xtask deny --fix` ran on the schedule, updated the crates \
         these advisories name, and `cargo deny check` is green against the result.\n\n\
         **Advisories cleared:** {}\n\n\
         ## What the gate said about the old lockfile\n\n> {}\n\n\
         ## What the bump did\n\n```text\n{}\n```\n\n\
         {}\
         ## Read this before merging\n\n\
         The last line above is the report's own warning, and it is why this is a pull request rather \
         than a merge: **the advisories gate is the only check that has run against this lockfile.** \
         `cargo update` moves semver-compatible versions, and a semver-compatible version can still \
         break a build or a test. Everything the push pipeline runs — build, clippy, tests, the \
         contract check, the Android build — runs on this pull request once it is allowed to, and \
         that is the check that has not happened yet. The bot opens this from its fork with read \
         access here, so the forge may hold that run for approval: if no checks are running, \
         approve the run from this page.\n\n\
         ## What this is not\n\n\
         Nothing here merges, and nothing here will merge this. The automation opens and a person \
         decides (ADR 0023). Closing this is not the end of the advisory: the vulnerable version is \
         still in the lock, so the next run reports the same ids and opens a pull request again. What \
         ends it is a merge, or a change that makes the advisory stop applying — and writing a \
         `deny.toml` `ignore` entry for a vulnerability is not something this job will ever do.\n\n\
         Opened by the nightly: `cargo xtask deny --fix`, then `cargo xtask advisory-pr`.\n",
        artefact.advisories.join(", "),
        artefact.verdict.replace('\n', "\n> "),
        artefact.report,
        snapshot_note(snapshot),
    )
}

/// Write the new lockfile on a branch and commit it, without its record.
///
/// **Without the record, and that is the point.** The artefact it was derived from is under
/// `target/`, which is ignored, and a bump that also committed its own record would be a bump whose
/// record a later run cannot regenerate. What goes with the lock is only what the lock determines
/// and a later run can regenerate: in the template, the archetypes snapshot when the refresh moved
/// it ([`staged_paths`]).
fn commit(
    branch: &str,
    lock: &str,
    artefact: &BumpArtefact,
    snapshot: &Snapshot,
    login: &str,
) -> Result<()> {
    fs::write("Cargo.lock", lock).context("write Cargo.lock in the checkout")?;

    git(&["checkout", "-B", branch], &[])?;
    let mut add = vec!["add", "--all", "--"];
    add.extend(staged_paths(snapshot));
    git(&add, &[])?;

    let refreshed = if *snapshot == Snapshot::Refreshed {
        format!("\n\nAlso refreshes {ARCHETYPES_SNAPSHOT} (`just refresh-archetypes-deps`).")
    } else {
        String::new()
    };
    let message = format!(
        "chore(deps): bump {} for {}\n\n`cargo xtask deny --fix` on the schedule:\n\n{}{refreshed}\n",
        artefact.packages.join(", "),
        artefact.advisories.join(", "),
        indent(&artefact.report),
    );
    // The runner's checkout has no identity of its own, and git refuses a commit without one.
    // The token's account, so a product whose bot has another name does not commit as this one.
    // `.invalid` is RFC 2606 reserved, so this address reaches nobody: the pull request is
    // attributed to the token's user by the forge, not by this line.
    let name = format!("user.name={login}");
    let email = format!("user.email={login}@noreply.invalid");
    git(&["-c", &name, "-c", &email, "commit", "-m", &message], &[])?;
    Ok(())
}

/// Push the branch to the token owner's fork ([`Forge::fork_git_url`]).
///
/// **Forced, for this one ref and nothing else** (`+HEAD:refs/heads/<branch>`), and only ever
/// reached when the dedupe found no open pull request for this advisory set. The branch name is a
/// function of the set ([`branch_name`]), and the dedupe reads only *open* pull requests. So a pull
/// request closed without merging leaves its branch in the fork, the next run reports the same set,
/// finds nothing open, and builds the same branch name again on a newer base. That is not a
/// fast-forward of what is there, and without the `+` every night after a close would fail at this
/// push until somebody deleted a branch in the bot's fork by hand.
///
/// What the force can overwrite, then, and what that costs:
///
/// - **The branch of a closed or merged pull request: nothing is lost.** The base repository keeps
///   `refs/pull/<n>/head` for every pull request, and a push to a head branch updates only *open*
///   pull requests (`GetUnmergedPullRequestsByHeadInfo` filters on `is_closed = false`), so the
///   closed one's recorded head, maintainers' commits included, stays where it was. (Not "its
///   commits are in the base": a squash or rebase merge leaves them out.)
/// - **The branch of an open pull request the dedupe missed: its commits are lost.** Maintainers
///   can push to the bump branch ([`Forge::allow_maintainer_edit`]), so this is the one case where
///   a person's commit is overwritten — the open pull request's head moves to the rebuilt bump, and
///   the `POST` that follows fails with the forge's "pull request already exists". It happens only
///   on a dedupe miss: the ids edited out of that pull request's title and body, or a pull request
///   for the same set opened between the dedupe and the push. A list too long to read is not a
///   miss; [`find_open_pull`] fails the run past [`MAX_OPEN_PULLS`] instead.
///
/// A plain push would refuse that last case, and would also fail every night after any close. The
/// close is the common case and the miss is the rare one, so the force wins, and this paragraph is
/// where the rare one is written down.
///
/// **No fork sync first.** git sends whatever objects the fork lacks, however stale its default
/// branch is, and the forge computes the pull request against the base repository's branch, not
/// the fork's (`GetCompareInfo` adds the base as a temporary remote). What does matter is
/// [`ensure_full_history`].
///
/// The token reaches git through `GIT_ASKPASS`, not through an argument. `git push
/// https://user:token@host/…` is the obvious way and it is worse than it looks: the token lands in
/// the process's argv, where `ps` and anything else on the runner can read it, and it reappears in
/// git's own error text when the push fails — which is the line somebody pastes into an issue. git's
/// documented hook for exactly this runs a named program with a prompt and reads the answer from its
/// stdout, so the token stays in this process's environment. The script goes in the system temp
/// directory rather than the workspace, because a runner's workspace survives between runs of a job
/// and nothing here should leave a file a later run can read.
///
/// `credential.helper=` with an empty value disables whatever helper the runner configured, so the
/// credentials git uses are the ones this names.
fn push(forge: &Forge, login: &str, branch: &str) -> Result<()> {
    let scratch = Scratch::new()?;
    let askpass = scratch.dir.join("askpass.sh");
    fs::write(
        &askpass,
        "#!/bin/sh\ncase \"$1\" in\n  *[Uu]sername*) printf '%s\\n' \"$ADVISORY_GIT_USERNAME\" ;;\n  *) printf '%s\\n' \"$ADVISORY_GIT_PASSWORD\" ;;\nesac\n",
    )
    .with_context(|| format!("write {}", askpass.display()))?;
    fs::set_permissions(&askpass, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("make {} executable", askpass.display()))?;

    let askpass_path = askpass.display().to_string();
    let args = push_args(forge, login, branch);
    let env = push_env(&askpass_path, login, &forge.token);
    let result = git(
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        &env.iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>(),
    );
    // `Scratch::drop` removes the script; the push's outcome must not depend on that.
    println!("{}", result?.trim());
    Ok(())
}

/// The push's argv after `git`: no helper, the fork's URL, the one forced ref. Nothing here may
/// carry the token, which a test asserts against this function, the one [`push`] runs.
fn push_args(forge: &Forge, login: &str, branch: &str) -> Vec<String> {
    vec![
        "-c".to_owned(),
        "credential.helper=".to_owned(),
        "push".to_owned(),
        forge.fork_git_url(login),
        push_refspec(branch),
    ]
}

/// The push's extra environment: where the token goes instead of argv, read by the askpass
/// script.
fn push_env(askpass: &str, login: &str, token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("GIT_ASKPASS", askpass.to_owned()),
        ("ADVISORY_GIT_USERNAME", login.to_owned()),
        ("ADVISORY_GIT_PASSWORD", token.to_owned()),
    ]
}

/// The one ref the push writes, forced. See [`push`] for why the `+` is safe here.
fn push_refspec(branch: &str) -> String {
    format!("+HEAD:refs/heads/{branch}")
}

/// Refuse to publish from a shallow checkout.
///
/// `actions/checkout` fetches one commit unless told otherwise, so the bump commit's parent is a
/// shallow tip. The push to the base repository never noticed: the base always had that tip. A
/// fork whose default branch is behind does not, so the push has to carry a commit whose parents
/// this clone does not have, and the receiving side refuses that unless `receive.shallowUpdate` is
/// set — which Forgejo 15 never sets. The forge's answer (`shallow update not allowed`) names
/// nothing useful, and whether it happens depends on how stale the fork is that night: a failure
/// that comes and goes. Refusing every shallow checkout makes it a setting instead —
/// `fetch-depth: 0` in `advisories.yaml`, which `cargo xtask check` also asserts.
///
/// `dir` is the checkout: the working directory in [`run`], a throwaway clone in the tests.
fn ensure_full_history(dir: &Path) -> Result<()> {
    // Not through `git()`, which returns stderr: the answer is on stdout.
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()
        .context("`git rev-parse` could not be run — is git in the dev shell?")?;
    if !output.status.success() {
        bail!(
            "`git rev-parse --is-shallow-repository` exited {}: {}",
            output.status.code().unwrap_or(1),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if String::from_utf8_lossy(&output.stdout).trim() == "true" {
        bail!(
            "nothing is published: the checkout is shallow, and a shallow clone cannot push the \
             bump to a fork that is behind the base (the forge refuses with `shallow update not \
             allowed`). Check out with `fetch-depth: 0`, or run `git fetch --unshallow` first."
        );
    }
    Ok(())
}

/// Run git, and carry its stderr into the error.
///
/// git writes the interesting half of a push to stderr even when the push succeeds, which is why the
/// success path returns it rather than swallowing it.
fn git(args: &[&str], extra_env: &[(&str, &str)]) -> Result<String> {
    let command = format!("git {}", args.join(" "));
    let output = Command::new("git")
        .args(args)
        .envs(extra_env.iter().copied())
        .output()
        .with_context(|| format!("`{command}` could not be run — is git in the dev shell?"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        bail!(
            "`{command}` exited {}: {}",
            output.status.code().unwrap_or(1),
            stderr.trim()
        );
    }
    Ok(stderr)
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A response body, shortened for an error line without cutting the end that names the problem.
fn clipped(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max {
        return trimmed.to_owned();
    }
    format!("…{}", &trimmed[trimmed.len() - max..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An artefact with these advisory ids and reports that say something distinguishable.
    fn artefact(ids: &[&str]) -> BumpArtefact {
        BumpArtefact {
            advisories: ids.iter().map(|id| (*id).to_owned()).collect(),
            packages: ids.iter().map(|id| format!("crate-{}", id.len())).collect(),
            updates: ids.iter().map(|id| format!("{id}@1.0.0")).collect(),
            lockfile_changed: true,
            verdict: "advisories: 4 vulnerabilities, 0 unmaintained; every one names a fix"
                .to_owned(),
            report: "advisory bump: 4 vulnerabilities, every one of them naming a fix; one `cargo update` with 3 of them, and `cargo deny check` is green after it".to_owned(),
        }
    }

    fn pull(title: &str, body: &str) -> Pull {
        Pull {
            title: title.to_owned(),
            body: body.to_owned(),
            html_url: "https://forge.invalid/pulls/1".to_owned(),
            number: 1,
            allow_maintainer_edit: false,
            head: None,
        }
    }

    /// A dedupe hit re-sends the maintainer-edit flag only for the bot's own fork head that lacks
    /// it: never for a legacy same-repository head (the bot has read there, so it would 403 every
    /// night), never for someone else's pull request, never twice.
    #[test]
    fn a_dedupe_hit_re_sends_the_maintainer_edit_only_for_the_bots_fork_head() {
        let parsed: Pull = serde_json::from_str(
            r#"{"number":161,"title":"t","body":"b","html_url":"u","allow_maintainer_edit":false,
                "head":{"ref":"refs/pull/161/head","repo":{"full_name":"advisory-bot/rust-app-template"}}}"#,
        )
        .expect("the list's shape");
        assert_eq!(parsed.number, 161);
        assert!(needs_maintainer_edit(
            &parsed,
            "advisory-bot",
            "rust-app-template"
        ));

        let with_head = |full_name: Option<&str>, editable: bool| Pull {
            allow_maintainer_edit: editable,
            head: Some(PullHead {
                repo: full_name.map(|name| RepoName {
                    full_name: name.to_owned(),
                }),
            }),
            ..pull("t", "b")
        };
        let owes = |pull: &Pull| needs_maintainer_edit(pull, "advisory-bot", "rust-app-template");

        // The forge compares names case-insensitively, and so does this.
        assert!(owes(&with_head(
            Some("Advisory-Bot/Rust-App-Template"),
            false
        )));
        // Already editable: nothing to send.
        assert!(!owes(&with_head(
            Some("advisory-bot/rust-app-template"),
            true
        )));
        // A pull request from before RT-122, its head in the base: never patched.
        assert!(!owes(&with_head(Some("manjo/rust-app-template"), false)));
        // Someone else's fork, a deleted head repository, no head at all.
        assert!(!owes(&with_head(Some("hermes/rust-app-template"), false)));
        assert!(!owes(&with_head(None, false)));
        assert!(!owes(&pull("t", "b")));
        // The bot's fork of something else is not this fork.
        assert!(!owes(&with_head(Some("advisory-bot/pilot"), false)));
    }

    /// The dedupe is the thing that decides whether a nightly writes to the repository, and it is
    /// the half no laptop can exercise: it reads a forge. So the predicate is a function rather
    /// than a closure inside a request, and these are its cases.
    #[test]
    fn a_pull_request_covers_the_set_only_when_it_names_every_advisory() {
        let ids: Vec<String> = ["RUSTSEC-2026-0111", "RUSTSEC-2026-0112"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();

        assert!(covers(
            &pull(
                "Advisory bump",
                "cleared RUSTSEC-2026-0111 and RUSTSEC-2026-0112"
            ),
            &ids
        ));
        // Half a set is not the same change: this branch bumps both crates at once, and a pull
        // request about one of them is a different diff.
        assert!(!covers(
            &pull("Advisory bump", "cleared RUSTSEC-2026-0111"),
            &ids
        ));
        // And two pull requests that between them name both are still not one that names both.
        assert!(!covers(&pull("RUSTSEC-2026-0111", ""), &ids));
    }

    #[test]
    fn the_body_is_what_the_dedupe_reads_because_the_title_is_capped() {
        let ids: Vec<String> = (0..6).map(|n| format!("RUSTSEC-2026-02{n}")).collect();
        let many: Vec<&str> = ids.iter().map(String::as_str).collect();
        let artefact = artefact(&many);
        let titled = pull(&title(&artefact), "");

        // The title alone cannot carry six ids, so a dedupe keyed on titles would open a duplicate
        // every night for exactly the largest bumps.
        assert!(!covers(&titled, &ids));
        assert!(covers(
            &pull(&title(&artefact), &body(&artefact, &Snapshot::NotHere)),
            &ids
        ));
    }

    #[test]
    fn a_branch_name_says_which_set_it_clears() {
        let one = branch_name(&artefact(&["RUSTSEC-2026-0111", "RUSTSEC-2026-0112"]));
        let same = branch_name(&artefact(&["RUSTSEC-2026-0112", "RUSTSEC-2026-0111"]));
        let other = branch_name(&artefact(&["RUSTSEC-2026-0111", "RUSTSEC-2026-0399"]));

        // Order is cargo-deny's emission order, which is not a stable identity: the same set
        // reported in a different order must not produce a second branch.
        assert_eq!(one, same);
        assert_ne!(one, other);
        assert!(one.starts_with("chore/advisories-RUSTSEC-2026-0111-"));
    }

    #[test]
    fn a_title_names_what_fits_and_counts_what_does_not() {
        let two = title(&artefact(&["RUSTSEC-2026-0111", "RUSTSEC-2026-0112"]));
        assert_eq!(two, "Advisory bump: RUSTSEC-2026-0111, RUSTSEC-2026-0112");

        let six = title(&artefact(&["a", "b", "c", "d", "e", "f"]));
        assert_eq!(six, "Advisory bump: a, b, c, d and 2 more");
    }

    /// What the ticket asks the body to carry, asserted rather than eyeballed: the verdict line and
    /// the lockfile diff, both verbatim out of the artefact, plus the sentence that says nobody here
    /// merges.
    #[test]
    fn the_body_carries_both_halves_of_the_gate_and_the_decision_that_keeps_it_open() {
        let artefact = artefact(&["RUSTSEC-2026-0111", "RUSTSEC-2026-0112"]);
        let text = body(&artefact, &Snapshot::NotHere);

        assert!(text.contains(artefact.verdict.as_str()), "{text}");
        assert!(text.contains(artefact.report.as_str()), "{text}");
        assert!(text.contains("RUSTSEC-2026-0112"), "{text}");
        assert!(
            text.contains("the advisories gate is the only check"),
            "{text}"
        );
        assert!(text.contains("Nothing here merges"), "{text}");
        // The consequence of deduping against open pull requests, said where a person decides.
        assert!(text.contains("opens a pull request again"), "{text}");
    }

    /// The credential is what must not leak, and argv is where a naive port would put it.
    ///
    /// `curl -u` is the obvious spelling and lands the token in `/proc/<pid>/cmdline`, which is
    /// world-readable on the runner; `-K <file>` is why [`Forge::curl`] exists. This asserts the
    /// file's contents are the credential and that nothing in an invocation carries it — the two
    /// halves of the property, pinned rather than left to a reader noticing.
    #[test]
    fn the_token_reaches_curl_through_its_configuration_and_not_its_arguments() {
        let forge = forge();

        assert_eq!(
            forge.curl_config(),
            "header = \"Authorization: token sekrit\"\n",
            "curl reads `header = \"…\"` from its -K file; a change here changes how the \
             credential is delivered"
        );

        // A token with the two characters curl's config parser treats specially must survive the
        // round trip rather than terminating the value early.
        let quoted = Forge {
            token: r#"a"b\c"#.to_owned(),
            ..self::forge()
        };
        assert_eq!(
            quoted.curl_config(),
            "header = \"Authorization: token a\\\"b\\\\c\"\n",
            "an unescaped quote would end the value and leave the rest of the token as a curl \
             option"
        );
    }

    /// The push `run` makes, as argv and environment: to the fork, one forced ref, no credential
    /// helper, and the token in the askpass variable and nowhere in argv.
    #[test]
    fn the_push_argv_goes_to_the_fork_and_never_carries_the_token() {
        let forge = forge();
        let args = push_args(
            &forge,
            "advisory-bot",
            "chore/advisories-RUSTSEC-2026-0111-abc",
        );
        assert_eq!(
            args,
            [
                "-c",
                "credential.helper=",
                "push",
                "https://forge.invalid/advisory-bot/rust-app-template.git",
                "+HEAD:refs/heads/chore/advisories-RUSTSEC-2026-0111-abc",
            ]
        );
        for arg in &args {
            assert!(!arg.contains(&forge.token), "argv carries the token: {arg}");
            assert!(!arg.contains("/manjo/"), "the push goes to the base: {arg}");
        }

        let env = push_env("/tmp/askpass.sh", "advisory-bot", &forge.token);
        let carrying: Vec<_> = env
            .iter()
            .filter(|(_, value)| value.contains(&forge.token))
            .map(|(key, _)| *key)
            .collect();
        assert_eq!(carrying, ["ADVISORY_GIT_PASSWORD"]);
        assert!(env.contains(&("ADVISORY_GIT_USERNAME", "advisory-bot".to_owned())));
        assert!(env.contains(&("GIT_ASKPASS", "/tmp/askpass.sh".to_owned())));
    }

    /// The create call `run` sends: the head on the fork, into the base branch, with the title
    /// and body it was given.
    #[test]
    fn the_pull_request_payload_names_the_fork_head_and_the_base() {
        let payload = pull_request_payload(
            "master",
            "advisory-bot",
            "chore/advisories-x",
            "Advisory bump: x",
            "body",
        );
        assert_eq!(
            payload,
            serde_json::json!({
                "head": "advisory-bot:chore/advisories-x",
                "base": "master",
                "title": "Advisory bump: x",
                "body": "body",
            })
        );
    }

    /// The maintainer-edit `PATCH` needs the index, so an answer without one is an error.
    #[test]
    fn the_created_pull_request_must_carry_its_number() {
        let opened = parse_opened(
            r#"{"number":161,"html_url":"https://forge.invalid/manjo/r/pulls/161","state":"open"}"#,
        )
        .expect("a created pull request");
        assert_eq!(opened.number, 161);
        assert_eq!(opened.html_url, "https://forge.invalid/manjo/r/pulls/161");
        assert!(parse_opened(r#"{"html_url":"https://forge.invalid/x"}"#).is_err());
        assert!(parse_opened("not json").is_err());
    }

    /// Pages of `size` pull requests, numbered from `first`, none of which covers anything.
    fn page(first: usize, size: usize) -> Vec<Pull> {
        (first..first + size)
            .map(|n| pull(&format!("PR {n}"), ""))
            .collect()
    }

    /// The dedupe reads until a short page, finds a match on any page, and refuses to answer
    /// "not open" past its bound rather than let a forced push run on a guess.
    #[test]
    fn the_dedupe_pages_until_a_short_page_and_fails_past_its_bound() {
        let ids = vec!["RUSTSEC-2026-0111".to_owned()];

        // Two full pages and a short one: three reads, nothing found.
        let mut asked = Vec::new();
        let found = find_open_pull(&ids, 50, |n| {
            asked.push(n);
            Ok(page(n * 100, if n < 3 { 50 } else { 7 }))
        })
        .expect("a short page ends the walk");
        assert!(found.is_none());
        assert_eq!(asked, [1, 2, 3]);

        // An empty first page: one read.
        let mut reads = 0;
        assert!(
            find_open_pull(&ids, 50, |_| {
                reads += 1;
                Ok(Vec::new())
            })
            .expect("empty")
            .is_none()
        );
        assert_eq!(reads, 1);

        // A match on the second page is found, and the walk stops there.
        let mut asked = Vec::new();
        let found = find_open_pull(&ids, 50, |n| {
            asked.push(n);
            let mut pulls = page(n * 100, 50);
            if n == 2 {
                pulls[10] = pull("Advisory bump", "cleared RUSTSEC-2026-0111");
            }
            Ok(pulls)
        })
        .expect("found");
        assert_eq!(found.expect("a match").body, "cleared RUSTSEC-2026-0111");
        assert_eq!(asked, [1, 2]);

        // Full pages forever: it stops at the bound, as an error, not as "none".
        let mut reads = 0;
        let error = find_open_pull(&ids, 50, |n| {
            reads += 1;
            Ok(page(n * 100, 50))
        })
        .expect_err("past the bound is a failure");
        assert_eq!(reads, MAX_OPEN_PULLS / 50);
        assert!(error.to_string().contains("forced"), "{error}");

        // And a failed read is the run's failure, not an empty list.
        assert!(find_open_pull(&ids, 50, |_| bail!("500")).is_err());
    }

    /// A shallow clone is refused and a full one is not, against real git, because the property is
    /// git's answer, not this function's logic.
    #[test]
    fn a_shallow_checkout_is_refused_and_a_full_one_is_not() {
        let root = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@noreply.invalid",
                    "-c",
                    "init.defaultBranch=master",
                    "-c",
                    "protocol.file.allow=always",
                ])
                .args(args)
                .current_dir(root.path())
                .output()
                .expect("git runs");
            assert!(
                status.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        };
        run(&["init", "-q", "source"]);
        for message in ["one", "two"] {
            run(&[
                "-C",
                "source",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ]);
        }
        let url = format!("file://{}", root.path().join("source").display());
        run(&["clone", "-q", "--depth", "1", &url, "shallow"]);
        run(&["clone", "-q", &url, "full"]);

        let error = ensure_full_history(&root.path().join("shallow"))
            .expect_err("a --depth 1 clone is shallow");
        assert!(error.to_string().contains("fetch-depth: 0"), "{error}");
        ensure_full_history(&root.path().join("full")).expect("a full clone is not shallow");
    }

    /// Two scratch directories alive at once are two directories, and dropping the inner one
    /// leaves the outer one's files alone — the nesting `send_json` and `curl_status` have.
    #[test]
    fn nested_scratch_directories_do_not_share_a_path() {
        let outer = Scratch::new().expect("outer");
        let payload = outer.dir.join("payload.json");
        fs::write(&payload, "{}").expect("payload");
        let outer_dir = outer.dir.clone();
        {
            let inner = Scratch::new().expect("inner");
            assert_ne!(inner.dir, outer.dir);
            let mode = fs::metadata(&inner.dir)
                .expect("inner")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        }
        assert!(
            payload.exists(),
            "the inner scratch removed the outer one's file"
        );
        drop(outer);
        assert!(!outer_dir.exists(), "the outer scratch removes itself");
    }

    /// A forge whose base is `manjo/rust-app-template`.
    fn forge() -> Forge {
        Forge {
            server: "https://forge.invalid/".to_owned(),
            owner: "manjo".to_owned(),
            repo: "rust-app-template".to_owned(),
            token: "sekrit".to_owned(),
            base: "master".to_owned(),
        }
    }

    /// The whole of RT-122 in two URLs: the API (dedupe, pull request) is the base's, and the push
    /// is the fork's. The fork is named after the base repository and owned by the token's
    /// account, never `manjo` and never a hard-coded repository name.
    #[test]
    fn the_push_goes_to_the_fork_and_the_pull_request_to_the_base() {
        let forge = forge();
        assert_eq!(
            forge.api("/pulls"),
            "https://forge.invalid/api/v1/repos/manjo/rust-app-template/pulls"
        );
        assert_eq!(
            forge.fork_git_url("advisory-bot"),
            "https://forge.invalid/advisory-bot/rust-app-template.git"
        );
        let product = Forge {
            owner: "acme".to_owned(),
            repo: "pilot".to_owned(),
            ..forge
        };
        assert_eq!(
            product.fork_git_url("acme-bot"),
            "https://forge.invalid/acme-bot/pilot.git"
        );
        // Forced, and for exactly one ref: never a bare `+HEAD` or a pattern.
        assert_eq!(
            push_refspec("chore/advisories-RUSTSEC-2026-0111-abc123"),
            "+HEAD:refs/heads/chore/advisories-RUSTSEC-2026-0111-abc123"
        );
    }

    /// The cross-repository head, spelled the way Forgejo 15's `parseCompareInfo` splits it: one
    /// colon, the account first. A bare branch would be read as a branch of the base, where the
    /// bot can no longer push.
    #[test]
    fn the_pull_request_head_names_the_fork_owner_and_the_branch() {
        let head = pull_head("advisory-bot", "chore/advisories-RUSTSEC-2026-0111-abc123");
        assert_eq!(
            head,
            "advisory-bot:chore/advisories-RUSTSEC-2026-0111-abc123"
        );
        assert_eq!(head.matches(':').count(), 1, "{head}");
    }

    #[test]
    fn the_login_is_the_forges_answer_and_an_empty_one_is_an_error() {
        assert_eq!(
            parse_login(r#"{"id":7,"login":"advisory-bot","full_name":""}"#).expect("login"),
            "advisory-bot"
        );
        assert!(parse_login(r#"{"id":7}"#).is_err());
        assert!(parse_login(r#"{"login":""}"#).is_err());
        assert!(parse_login("not json").is_err());
    }

    /// The fork check is what turns a missing setup step into a message that says how to do it,
    /// rather than a push or a `POST` failing with the forge's words. Every branch of it.
    #[test]
    fn the_fork_must_exist_and_be_a_fork_of_the_base() {
        let forge = forge();
        let answer = |fork: bool, parent: Option<&str>| {
            serde_json::json!({
                "full_name": "advisory-bot/rust-app-template",
                "fork": fork,
                "parent": parent.map(|name| serde_json::json!({ "full_name": name })),
            })
            .to_string()
        };

        // The fork of the base: nothing to say. Case does not matter, as it does not to the forge.
        assert_eq!(
            fork_problem(
                &forge,
                "advisory-bot",
                200,
                &answer(true, Some("manjo/rust-app-template"))
            ),
            None
        );
        assert_eq!(
            fork_problem(
                &forge,
                "advisory-bot",
                200,
                &answer(true, Some("Manjo/Rust-App-Template"))
            ),
            None
        );

        // Missing: say how to create it, and that the base access is read.
        let missing = fork_problem(&forge, "advisory-bot", 404, r#"{"message":"not found"}"#)
            .expect("a missing fork is a problem");
        assert!(
            missing.contains("advisory-bot/rust-app-template does not exist"),
            "{missing}"
        );
        assert!(
            missing.contains("POST /api/v1/repos/manjo/rust-app-template/forks"),
            "{missing}"
        );
        assert!(missing.contains("read, not write"), "{missing}");
        // A fork already there under another name cannot be forked again; it is renamed.
        assert!(
            missing.contains("rename that fork to rust-app-template"),
            "{missing}"
        );

        // A repository of that name that is not a fork at all.
        let plain = fork_problem(&forge, "advisory-bot", 200, &answer(false, None))
            .expect("a plain repository is a problem");
        assert!(
            plain.contains("is not a fork of manjo/rust-app-template"),
            "{plain}"
        );

        // A fork of something else: the push and the forge would disagree about where the head is.
        let elsewhere = fork_problem(
            &forge,
            "advisory-bot",
            200,
            &answer(true, Some("hermes/rust-app-template")),
        )
        .expect("a fork of another repository is a problem");
        assert!(
            elsewhere.contains("is a fork of hermes/rust-app-template"),
            "{elsewhere}"
        );

        // Any other answer is carried, not guessed at.
        let denied = fork_problem(
            &forge,
            "advisory-bot",
            403,
            "token does not have read:repository",
        )
        .expect("a 403 is a problem");
        assert!(denied.contains("403"), "{denied}");
        assert!(denied.contains("read:repository"), "{denied}");
        assert!(fork_problem(&forge, "advisory-bot", 200, "<html>").is_some());
    }

    /// The template, where the bump moved a product lock: the snapshot is committed with the lock,
    /// and the body says why.
    #[test]
    fn a_refreshed_snapshot_is_committed_with_the_lock_in_the_template() {
        let snapshot = refresh_snapshot(true, || Ok(()), || Ok(true));
        assert_eq!(snapshot, Snapshot::Refreshed);
        assert_eq!(staged_paths(&snapshot), ["Cargo.lock", ARCHETYPES_SNAPSHOT]);
        let text = body(&artefact(&["RUSTSEC-2026-0111"]), &snapshot);
        assert!(text.contains("## The archetypes snapshot\n"), "{text}");
        assert!(text.contains(ARCHETYPES_SNAPSHOT), "{text}");
    }

    /// The template, where the bump touched nothing a product uses: the commit and the body are the
    /// ones a run before RT-93 made.
    #[test]
    fn an_unchanged_snapshot_leaves_the_commit_and_the_body_as_they_were() {
        let snapshot = refresh_snapshot(true, || Ok(()), || Ok(false));
        assert_eq!(snapshot, Snapshot::Unchanged);
        assert_eq!(staged_paths(&snapshot), ["Cargo.lock"]);
        let artefact = artefact(&["RUSTSEC-2026-0111"]);
        assert_eq!(
            body(&artefact, &snapshot),
            body(&artefact, &Snapshot::NotHere)
        );
        assert!(!body(&artefact, &snapshot).contains("archetypes"));
    }

    /// A product has no snapshot and no recipe to refresh it: nothing is run, whatever the tree
    /// holds, and the run is exactly what it was before.
    #[test]
    fn a_product_never_runs_the_refresh() {
        let product = tempfile::tempdir().expect("tempdir");
        fs::write(
            product.path().join("flake.nix"),
            "{ inputs.template.url = \"git+https://forge.invalid/t\"; }\n",
        )
        .expect("flake.nix");
        assert!(!archetypes_snapshot_here(product.path()));
        // Not even a stray directory of that name makes a product a template.
        fs::create_dir_all(product.path().join(ARCHETYPES_SNAPSHOT)).expect("snapshot dir");
        assert!(!archetypes_snapshot_here(product.path()));

        let snapshot = refresh_snapshot(
            archetypes_snapshot_here(product.path()),
            || panic!("a product ran the template's refresh"),
            || panic!("a product asked git about the template's snapshot"),
        );
        assert_eq!(snapshot, Snapshot::NotHere);
        assert_eq!(staged_paths(&snapshot), ["Cargo.lock"]);

        // And the template's shape, for contrast: no origin record, the directory present.
        let template = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(template.path().join(ARCHETYPES_SNAPSHOT)).expect("snapshot dir");
        assert!(archetypes_snapshot_here(template.path()));
    }

    /// The gate, on the tree this runs in: true in the template, false in every product generated
    /// from it. Run in a product, this is the proof that its bot never reaches the refresh.
    #[test]
    fn the_refresh_runs_in_the_template_and_in_no_product() {
        let root = crate::repo::root();
        assert_eq!(
            archetypes_snapshot_here(&root),
            !crate::repo::is_product(&root),
            "the template carries {ARCHETYPES_SNAPSHOT} and a product must not"
        );
    }

    /// The refresh runs without the credential, and bounded twice: the token is removed from the
    /// child's environment (and so from `just`, devenv and the Nix client under it), and `timeout`
    /// kills what ignores its SIGTERM. `get_envs` reports a removed variable as `None`, which is
    /// the removal itself, not the absence of a setting.
    #[test]
    fn the_refresh_runs_without_the_token_and_is_killed_after_its_timeout() {
        let command = refresh_command();
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "ADVISORY_PR_TOKEN" && value.is_none()),
            "the refresh must not inherit ADVISORY_PR_TOKEN: {:?}",
            command.get_envs().collect::<Vec<_>>()
        );
        assert_eq!(command.get_program(), "timeout");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "-k",
                REFRESH_KILL_AFTER_SECS,
                REFRESH_TIMEOUT_SECS,
                "just",
                "refresh-archetypes-deps"
            ],
            "`-k` is what bounds a refresh that ignores SIGTERM"
        );
    }

    /// The flow `run` uses, end to end with the effects stubbed: a refresh that fails still
    /// reaches the publish step, once, with the lock alone and a body that says the snapshot is
    /// stale.
    #[test]
    fn a_failed_refresh_still_publishes_the_lock_pull_request_with_the_stale_note() {
        let artefact = artefact(&["RUSTSEC-2026-0111"]);
        let mut published = Vec::new();
        refresh_then_publish(
            true,
            || bail!("`just refresh-archetypes-deps` exited 137"),
            || panic!("asked git after a failed refresh"),
            |snapshot| {
                published.push((staged_paths(snapshot), body(&artefact, snapshot)));
                Ok(())
            },
        )
        .expect("a failed refresh is not the run's failure");
        assert_eq!(
            published.len(),
            1,
            "the pull request is published exactly once"
        );
        let (staged, text) = &published[0];
        assert_eq!(staged, &["Cargo.lock"]);
        assert!(
            text.contains("## The archetypes snapshot is stale"),
            "{text}"
        );
        assert!(text.contains("exited 137"), "{text}");

        // And a publish that fails is still the run's failure: nothing swallows it.
        assert!(
            refresh_then_publish(false, || Ok(()), || Ok(false), |_| bail!("push refused"))
                .is_err()
        );
    }

    /// A refresh that fails costs the snapshot, never the advisory fix: the lock is committed
    /// alone, and the body says the snapshot is stale and why. (That the publish still happens is
    /// the test above; this one pins the outcome and the body.)
    #[test]
    fn a_failed_refresh_commits_the_lock_alone_and_the_body_says_why() {
        let snapshot = refresh_snapshot(
            true,
            || bail!("`just refresh-archetypes-deps` exited 124"),
            || panic!("asked git after a failed refresh"),
        );
        assert_eq!(
            snapshot,
            Snapshot::Failed("`just refresh-archetypes-deps` exited 124".to_owned())
        );
        assert_eq!(staged_paths(&snapshot), ["Cargo.lock"]);
        let artefact = artefact(&["RUSTSEC-2026-0111"]);
        let text = body(&artefact, &snapshot);
        assert!(
            text.contains("## The archetypes snapshot is stale"),
            "{text}"
        );
        assert!(text.contains("exited 124"), "{text}");
        assert!(text.contains("just refresh-archetypes-deps"), "{text}");
        // Everything the body said before is still there.
        assert!(text.contains(artefact.report.as_str()), "{text}");
        assert!(text.contains("Nothing here merges"), "{text}");

        // A failing `git status` after a good refresh is the same outcome.
        assert!(matches!(
            refresh_snapshot(true, || Ok(()), || bail!("git status exited 128")),
            Snapshot::Failed(_)
        ));
    }
}
