# 0023. The nightly's pull request is opened by a scoped token and never merged

- **Status:** Accepted
- **Date:** 2026-10-24
- **Amended:** 2026-11-27 — the bot publishes from its own fork (RT-122). The branch goes to
  `{login}/{repo}` and the pull request is opened here with `head = "{login}:{branch}"`, so the bot
  needs only read on this repository, the token gains `read:user` to learn `{login}`, and the pull
  request is made editable by maintainers, so they can still push fixes to it. Amended
  rather than superseded: one scoped token, never merging, the dedupe on open pull requests, and
  branch protection all stand. See the amendment at the end.

## Context

`cargo xtask deny --fix` (RT-41 part A) turns a red advisories nightly into a rewritten
`Cargo.lock` whenever every finding is a vulnerability naming something to move to. That is
useful on a laptop with no credential anywhere. For the *nightly* to produce it, something has
to get the lockfile out of the scheduled job and into a pull request, and that needs a
credential this repository does not have.

**It does not have one at all.** `grep -rn "token\|TOKEN\|secrets\." .forgejo/` returns nothing:
neither `ci.yaml` nor `advisories.yaml` nor `preflight.sh` reads a secret, and the only things
the workflows take from the forge are the six `vars` mappings for the Dagger engine address and
the Nix substituters. Whatever is installed for this will be the first write credential in this
CI, which is why the record comes before the credential rather than after it — RT-41's own
acceptance criterion says so, and it is the cheaper order: a token's scope is almost impossible
to narrow once a job depends on it.

*(The state of the world this paragraph describes is gone, and the decision is unaffected —
which is the reason to say so rather than quietly leave it. [ADR 0024](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/9a40690b725310f872572c0b9450c35da9615e1f/docs/adr/0024-the-pipeline-is-derivations-and-a-shell.md) retired that pipeline:
`preflight.sh` and the six `vars` mappings were deleted with it, and the workflows now named
`ci.yaml` and `advisories.yaml` are different files that took over the names. What survives
untouched is the part this record is about — one scoped secret, on the one step that pushes, in
the nightly and nowhere else — and the invariant that guards it
(`the_scheduled_checkout_persists_no_credentials`) reads the renamed `advisories.yaml`.)*

Three facts about this forge shape the decision, all measured against
`forge.ugalabugala.org`, Forgejo **15.0.9** (`GET /api/v1/version` → `{"version":"15.0.9"}`).

**Reading the open pull requests needs no credential.**
`GET /api/v1/repos/manjo/rust-app-template/pulls?state=open` answers `200` unauthenticated,
currently `[]`. So "do not open a second pull request for a finding a still-open one already
covers" — RT-41's dedupe criterion — is a read the job can do with no token, and the token is
needed only for the write.

**A merged AGit pull request does not delete its branch.** Learned while cleaning up #53, #54
and #55: an AGit pull request's head is `refs/pull/<n>/head`, a ref separate from whatever branch
was pushed, and all three pushed branches survived their merges. Branch existence is therefore
*not* a usable "already handled" signal, and anything keyed on it would open a second pull
request every night.

**GitLab's `merge_request.*` push options do nothing here.** Measured in RT-31's run, on this
forge: Forgejo accepts `git push -o merge_request.create` without complaint, ignores it, and
prints its ordinary "create a pull request" compare URL. An earlier automation in this repository
read that URL as evidence of a created pull request and reported success over a pull request that
did not exist. The URL is advice, not a receipt. The two facts above were re-measured for this
record; this one is RT-31's and is cited rather than repeated, because reproducing it means
pushing a branch.

And one fact from this repository's own history decides what the job is allowed to do. The zbus
trio — RUSTSEC-2026-0370, 0371 and 0372, `zvariant`, `zbus_names` and `zvariant_derive` — is a
case where the mechanically correct upgrade was the wrong answer. zbus 6 merged those crates;
`ashpd` pins `zbus = "^5.13"` and nothing in this tree can take zbus 6, so no `cargo update`
clears them. The answer was three `ignore` entries in `deny.toml` with the puller named by hand.
A gate cannot tell that case from the other one, which is exactly why RT-40 reports the two
categories and refuses to choose between them, and why `--fix` acts only when there is no
`unmaintained` finding anywhere in the verdict.

## Decision

**A Forgejo API token, held as a repository secret, used only to push a branch and `POST` a pull
request. The job never merges.**

**The credential is a token, not a deploy key.** Both can push. The token wins on the half that
is not pushing:

- Opening the pull request is `POST /api/v1/repos/{owner}/{repo}/pulls`, which answers with the
  created pull request's number and URL. That is a receipt. The deploy-key alternative is an
  AGit push to `refs/for/master`, whose result has to be read out of git's own stderr — and the
  push options that carry a title and body (`-o topic=`, `-o title=`, `-o description=`) are
  **single-line only**, so RT-41's required pull request body (RT-40's verdict line *and* the
  lockfile diff) cannot be sent that way at all. A second API call to fill the body needs the
  token anyway, at which point the key buys nothing.
- An AGit pull request's head is `refs/pull/<n>/head`. Combined with the branch surviving the
  merge, that makes the dedupe key awkward in exactly the direction that matters: the job has to
  decide "is this advisory already in flight?", and the API's open-PR list answers it directly
  while a ref under `refs/pull/` answers a different question.

**Scope: write to this repository's code and pull requests, and nothing else.** On Forgejo that
is `write:repository` — which is also the coarsest thing in this decision and the reason the
next paragraph exists. `write:issue` is not needed: a pull request is created through the
`pulls` endpoint, and the job posts no comments. No `write:organization`, no `write:admin`, no
`write:user`. The token belongs to a machine account with access to this one repository, not to
a human account that happens to have the rights; a human's token carries every repository that
human can reach, and the blast radius of a leak should be one lockfile.

*(Since the 2026-11-27 amendment the scope is `write:repository` and `read:user`, and the
`write:repository` half reaches the bot's own fork, not this repository: the bot has read here.
See the amendment at the end.)*

**A token that can push to `master` is the thing to avoid, and Forgejo's branch protection on
`master` is how that is enforced rather than hoped.** `write:repository` is a repository-wide
scope — it does not come in a per-branch flavour — so the push target cannot be narrowed by
scoping. It has to be narrowed by the forge: `master` protected, direct pushes refused, and the
only way in is a pull request a human approves. This is a brace-and-belt arrangement on purpose:
the job is written to push a side branch, and the protection is what makes that a *fact* rather
than a property of the job's current source.

**The job never merges, and that is a decision about the credential as much as about the code.**
A lockfile bump that passes `cargo deny check` has passed exactly one gate. `cargo update` can
move a semver-compatible version that changes behaviour, and the advisories check cannot see it —
the compile and test gates can, which is why the pull request is the unit here. And the zbus trio
is the case where the gate itself is not the authority: the mechanically correct upgrade was
refused by a transitive pin, and the right answer was an `ignore` entry, a `deny.toml` edit this
job must never make. Merging would mean the job deciding that a green advisories run is the whole
question. It is not, and nothing in the job knows that.

## Consequences

The nightly's write capability is one branch and one pull request. Everything else it needs —
the open-PR list for dedupe, the advisory database, the verdict — it already has or can read
unauthenticated.

`--fix` stays useful with no credential installed at all. That is the state after RT-41 part A
and it is the fallback if the token is ever revoked: the nightly reports, a person runs one
command. The part this record authorises is the round trip, not the fix.

The secret is a repository secret in `advisories.yaml`'s job, mapped into the step that needs it
and no other. `ci.yaml` does not get it: a per-push job with a write token is a credential
reachable from every pull request branch, including one an outside contributor wrote, and
advisories deliberately do not run there anyway (`advisories.yaml`'s own header says why).

Rotation is manual and the record is the reminder: a Forgejo token has no expiry by default, so
whoever installs it sets one. A job that silently stops opening pull requests when the token
expires looks exactly like a job with nothing to report, which is the failure mode this whole
line of tickets exists to close — so the step must fail loudly on a `401`, not skip.

## What was rejected, and why

**No credential at all — the nightly keeps reporting, a person runs `--fix`.** This is the status
quo after RT-41 part A, and part A makes it considerably more defensible than it was: the round
trip is now one command on a laptop rather than *read the advisory prose, work out which crate,
type the `cargo update`, re-run the gate*. What it does not fix is latency. An advisory published
on a Friday night waits for somebody to read a notification, and the whole point of the schedule
is that the finding is a function of the date rather than of anyone's attention. It is recorded
here because it is the option this record spends a credential to beat, and because it is where
the repository falls back to if the token is a mistake.

**An SSH deploy key with write access, pushing to `refs/for/master` (AGit).** No API token, no
secret beyond the key, and Forgejo creates the pull request from the push itself. Rejected on the
two measured facts above: the push options that would carry the pull request's body are
single-line only, so RT-41's "the body carries the verdict line and the lockfile diff" cannot be
satisfied by the push; and the resulting pull request's head is `refs/pull/<n>/head`, which makes
the dedupe key the awkward one. A deploy key is also not meaningfully narrower than the token —
both can push to any unprotected branch — so the narrowing that matters comes from branch
protection either way, and the key does not buy it.

**`git push -o merge_request.create`, GitLab's push options.** Zero credential surface beyond the
push, and it is what the ticket originally named. It does not work on this forge: Forgejo 15.0.9
ignores the option and prints a compare URL, and an automation here has already read that URL as
a created pull request. Rejected as a thing that does not exist, and recorded because the failure
mode is *silent success*, which is worse than an error.

**The job merges when the gate is green.** Rejected on the zbus trio, which is this repository's
own counterexample and the reason RT-40 stops at reporting: a green advisories run does not mean
the upgrade is right, it means one of four checks is happy. See the Decision above.

**A `GITHUB_TOKEN`-style automatic per-job token.** Forgejo does expose a job token, and leaning
on it would mean no secret to install or rotate. Not taken here: its permissions are the forge's
default for the actor that triggered the run, which for a `schedule` event is not something this
repository controls or can see from its own files, and a credential whose scope is decided
elsewhere is the opposite of what this record is for. If it turns out to be exactly
`write:repository` on this instance, that is a measurement and an amendment, not an assumption.

## Amendment, 2026-11-27: the bot publishes from its fork (RT-122)

**Context.** The homelab's trusted-CI dispatcher (HOM-32) gives a `master` push run the CI upload
credentials (ncps and sccache) only when no account outside its trust list can write to the
repository. `advisory-bot` was a write collaborator here for one reason: `cargo xtask advisory-pr`
pushed its bump branch into this repository. That alone made every trusted run on `master` fall
back to untrusted. The write was never needed for what the bot does. It proposes, and anyone who
can read a repository can propose to it from a fork, the way `hermes` already does (Forgejo
`flow: 0`, head repository `hermes/rust-app-template`).

**Decision.** The bot has **read** on this repository and owns a fork of it under the same name.
The step:

- asks the forge which account the token is (`GET /api/v1/user`), not `GITHUB_ACTOR`. In a
  scheduled run that variable names the job's actor, and the fork is the token's;
- checks that `{login}/{repo}` exists and is a fork of *this* repository, and fails naming the
  setup below when it is not;
- pushes the branch to `{server}/{login}/{repo}.git`, with `GIT_ASKPASS` and no token in argv, as
  before;
- opens the pull request here, `POST /repos/{owner}/{repo}/pulls` with
  `head = "{login}:{branch}"`, and deduplicates against this repository's open pull requests,
  as before, but now reading every page of them;
- marks the pull request editable by maintainers
  (`PATCH /repos/{owner}/{repo}/pulls/{index}`, `{"allow_maintainer_edit": true}`). When the
  branch was in this repository, a maintainer could push a fix to it. On the bot's fork only this
  flag allows that, and the create call cannot set it (`CreatePullRequestOption` has no such
  field, and the column defaults to false). A failure here comes after the pull request exists,
  so the run says the pull request is open but not maintainer-editable, and fails. Only the
  poster can set the flag (`SetAllowEdits`), so the next nights fix it themselves. A dedupe hit
  whose head is the bot's fork and which is still not editable gets the `PATCH` again. A legacy
  pull request with its head in this repository never does, because the bot has only read here
  and the `PATCH` would 403 every night.

All of it was measured against the Forgejo source the forge runs (now **15.0.12**), not assumed:

- **The head spelling.** `parseCompareInfo` (`routers/api/v1/repo/pull.go`) splits `head` on `:`.
  One part is a branch of the base, two are `<user>:<branch>`, more is a 404. The user part names
  an account: the forge then takes that account's fork of the base by relationship
  (`GetForkedRepo`), whatever it is called. A user has at most one fork of a repository
  (`ErrForkAlreadyExist`). So the check that the repository at `{login}/{repo}` is that fork is
  what makes the URL the push uses and the repository the forge reads the same one.
- **Read is enough to open it.** The same function asks for read on the base's code and pull
  requests, and read on the head's code. The route adds `reqToken()` and nothing that needs write.
- **Who may make it editable.** `SetAllowEdits` (`services/pull/edits.go`) allows the pull
  request's poster when it can write the head repository: the bot, on its own fork.
- **The scope.** The pulls endpoints and the fork lookup sit under
  `tokenRequiresScopes(Repository)` (`routers/api/v1/api.go`). The `POST` and the `PATCH` on this
  repository need `write:repository`, the `GET`s need read, and write implies read. The git push
  checks the same category (`CheckRepoScopedToken`, `routers/web/repo/githttp.go`), so pushing to
  the bot's own fork is `write:repository` too. **`GET /api/v1/user` is under
  `tokenRequiresScopes(User)`,** so the token needs `read:user` as well. Without it the answer is
  403 `token does not have at least one of required scope(s): [read:user]`. `write:issue` is still
  not needed: `/pulls` is not in the issue group. `read:user` is the price of not trusting
  `GITHUB_ACTOR`, and it buys more than the profile, emails and settings: every `GET` in the
  `/user` group answers to it. That includes `GET /user/actions/runners/registration-token`,
  which returns the bot's active runner registration token and **creates one** if there is none
  (`routers/api/v1/shared/runners.go`), so a leaked token can register a runner for the bot's
  own repositories, its forks. It also covers the bot's user-level Actions variables, with their
  values, its runners' jobs, and its hooks. The reach is small, because the forks hold no secrets,
  the bot keeps Actions off on them (setup, below), and this repository's fork-PR CI runs on this
  repository's runners. But it is real, which is why it is written here.
- **The API credential is the token header.** curl's `-K` file carries
  `Authorization: token …`, not `user = "name:token"`. The first call is the one that learns the
  name, and Forgejo ignores a basic-auth username when the password is a token
  (`services/auth/method/basic.go`), so the old label only looked like an identity.

Three consequences of pushing somewhere that is not the base, all in the code with their
reasoning:

- **The checkout fetches the whole history** (`fetch-depth: 0`). With one commit, the bump's parent
  is a shallow tip. A fork behind the base lacks it, and git refuses to receive from a shallow
  clone unless `receive.shallowUpdate` is set, which Forgejo never sets. So the nightly would
  have failed exactly on the nights the fork was stale. `advisory-pr` refuses a shallow checkout,
  and `cargo xtask check` asserts the setting. No fork sync is needed: git sends what the fork
  lacks, and the forge compares the pull request against the base's branch (`GetCompareInfo` adds
  the base as a temporary remote), not the fork's.
- **The push is forced for its one ref** (`+HEAD:refs/heads/<branch>`), and it runs only when the
  dedupe found no open pull request for this advisory set. The branch name is a function of the
  advisory set, and the dedupe reads only open pull requests. So after a close without merging,
  the next night rebuilds the same name on a newer base, which is not a fast-forward. Without the
  `+`, every night after a close would fail until somebody deleted the branch in the fork. What
  the force overwrites:
  - **A closed or merged pull request's branch: nothing is lost.** This repository keeps
    `refs/pull/<n>/head` for every pull request, and a push to a head branch updates only open
    pull requests (`GetUnmergedPullRequestsByHeadInfo` filters on `is_closed = false`), so the
    closed one's recorded head stays. "Its commits are already in the base" would not be the
    reason: a squash or rebase merge leaves them out.
  - **An open pull request's branch, when the dedupe missed it: a maintainer's commit on it is
    lost.** Maintainers can push to that branch now, so this is the one way a person's work is
    overwritten. It takes a miss: the ids edited out of that pull request's title and body, or a
    pull request for the same set opened between the dedupe and the push. The `POST` after it then
    fails with the forge's "pull request already exists", so the run is red when it happens.
- **The dedupe reads every page.** The forge caps a page at its `MAX_RESPONSE_ITEMS` (50 here,
  from `GET /api/v1/settings/api`), whatever `limit` asks for. The old single request of "100" was
  50, and anything past it was invisible. The dedupe now reads pages until a short one. Past 1000
  open pull requests it fails rather than answer "not open", because the push after that answer is
  forced.

**What stands.** One scoped secret, in the nightly, on one step. Never merging. Deduplicating on
open pull requests. Branch protection on `master`, which is now belt and braces twice over: the
token cannot reach this repository's branches at all.

**One-time setup**, per repository that runs the nightly (the template and every product):

1. As the bot, fork the repository under the same name: the Fork button, or
   `POST /api/v1/repos/{owner}/{repo}/forks` with the bot's token. If the bot already has a fork
   under another name, or the base was renamed after the fork was made, rename that fork. Forking
   again fails, because a user has one fork of a repository.
2. Disable Actions on the fork. The fork never needs them, because fork-PR CI runs in this
   repository. Left on, `advisories.yaml` can start running in the fork at 06:17. Forking
   registers no schedules, but saving the fork's unit settings with Actions enabled does, and so
   does a push to its default branch (`services/repository/setting.go`,
   `services/actions/notifier_helper.go`). It would then fail every night where nobody looks.
3. Mint the bot's token with `write:repository` and `read:user`, set an expiry, and store it as
   `ADVISORY_PR_TOKEN`.
4. Set the bot's collaborator access on the base repository to **read**.
5. Expect the bot's CI runs to wait for approval, and approve them from the pull request. A fork
   pull request is implicitly trusted to run workflows only when its poster can write the Actions
   unit of the base (`services/actions/trust.go`). With read, a run needs an explicit "always
   trust", and that is **not** permanent. The trust row is deleted after 90 days without a run
   that checked it (`RevokeInactiveActionUser`, `models/actions/user.go`, swept weekly), and the bot
   opens pull requests only when a fixable advisory lands. A bump months after the last one will
   wait for approval again. The nightly stays green meanwhile ("already covers"), so the pull
   request page is the only place that shows it. Whether HOM-32 counts that per-repository trust
   flag as anything is that ticket's question. It is not write access to the repository.

**Rollout order.** The forge-side steps come first and the code merges last. The new code
refuses to run without the fork and without `read:user`, so merging before either fails loudly
from the first night with a bump: the fork check names the setup, or `/user` answers 403. A night
with nothing to publish exits 0 before either check runs, so the failure waits for the first
bump. The live estate did it this way: the
fork, the read grant and the new token through tofunix, then this change. Between the read grant
and the merge, a night with a bump fails at the old code's push to this repository, which read
now refuses. That is red, not quiet, and it ends with the merge. An estate that wants no such
night can do the read grant last instead: fork, token, merge, read.

**Not taken, and not measured: a repository-restricted token.** Forgejo 15 can limit a token to
named repositories (`models/auth/access_token_resource.go`, enforced through a permission reducer,
`models/repo/authz.go`). A token limited to the bot's fork could not write here even if the
collaborator setting regressed, and the base, being public, would still be readable. Nobody has
checked whether the pull-request `POST` passes the reducer with such a token, so it is recorded as
a possible narrowing, not a requirement.

**What was rejected.**

- **Keeping write and adding the bot to the trust list.** That spends the property HOM-32 exists
  for on an account whose only need was one branch a night.
- **A workflow variable naming the bot's login.** No new scope, but it is a second record of the
  account that can disagree with the token, and the step would push to a fork the token does not
  own and fail with the forge's words, not its own.
- **Syncing the fork before pushing** (`POST /repos/{login}/{repo}/sync_fork`). A second write,
  and a race with `master` moving, to fix a problem the full history fixes without either.
- **Finding the fork through `GET /repos/{owner}/{repo}/forks` instead of `/user`.** Repository
  scope only, so no `read:user`, and the listing gives the fork's real name. It was kept as an
  option and not taken. The fork is identified by `permissions.admin` across a paginated list of
  every fork of the base, which picks "a fork this token administers", not "the token's fork".
  `/user` answers who the token is directly, and its cost is the reach written down above.
- **Telling maintainers to refresh after merging, rather than making the branch editable.**
  This leaves the bump branch writable by the bot alone. But a semver-compatible bump that breaks
  a build, which the body says can happen, could then only be fixed in a second pull request.
