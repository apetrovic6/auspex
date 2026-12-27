# 0031. The product is its own token issuer: email/password and Sign in with Google

- **Status:** Accepted
- **Date:** 2026-11-14
- **Amended:** 2026-11-14 after the slice 1 security review: one lineage outside the grace
  window (see "Refresh families"), and upper bounds on the token lifetimes. Again after the
  slice 2 security review (#110): a verification link needs the password, an unverified
  address can be registered again, and the outbox holds no token (see "The gaps fishing has").
  Again for RT-64 slice 4a (2026-11-20): password change returns a fresh family, the two
  protected `AuthService` methods, eager revocation at deactivation, and a credential guard on
  every sign-in's insert (see "Revocation, as built in slice 4a"). Again for RT-64 slice 4b
  (2026-11-21): forgot queues an unconditional request row and the sender resolves the account,
  a reset returns no session and, on an unverified account, removes every non-password identity,
  and `reset_token_ttl_seconds` (see "Password reset, as built in slice 4b"). Again for RT-96
  (2026-11-21): a send that may have reached the relay keeps its reset link counted, a relay's
  refusal reply does not, and the cap's reliance on replica clocks is stated (same section).
  Again for RT-64 slice 3b (2026-11-22): the issuer's own web pages and session cookie, sign-in
  revoking the session it replaces, logout that always clears, and `cookie_key` read only by a
  web issuer (see "The web, signed in, as built in slice 3b"). Again for RT-64 slice 3c
  (2026-11-23): the forgot, reset and change pages, and `POST /auth/password/change`'s session
  from the cookie (see "Reset and change on the web, as built in slice 3c").
- **Amended:** 2026-12-04 — the periodic sweeper (RT-125): expired refresh tokens and spent or
  expired one-time tokens are deleted a retention after they stop being usable, in bounded batches,
  by an in-process task with settings of its own (`[auth.sweeper]`), and `refresh_tokens (expires_at)`
  is indexed for it. A refresh token is kept while its family has a live member. Sent mail stays with
  the outbox sender (RT-90). `one_time_tokens (user_id)` is still not indexed. See "Expired rows, as built for RT-125".

## Context

ADRs 0027, 0028 and 0029 made authentication something a product adds with a generator, and
assumed an outside OpenID Connect provider. The product verifies that provider's access tokens
(0027). Native shells log in to it with `oauth2` (0028). The web shell logs in through the
service, which keeps the provider's refresh token in an encrypted `__Host-session` cookie (0029).
That stays the homelab and enterprise option: Pocket ID or Keycloak, run by whoever runs the
product.

The owner's direction (2026-11-14) adds a second option for consumer products. A consumer can't be
asked to run an identity provider, or to sign in through one they've never heard of. Consumer
products get **email/password**, ported from the auth in the owner's `fishing` project, and
**Sign in with Google**. This has to land before the roles add-on (RT-62), which needs the
product's own user accounts to hang roles on.

That makes the service the **issuer**: it stores credentials, mints the access tokens its handlers
accept, and keeps the refresh state. ADR 0012 refused all of that as a *default*: "password
storage and hashing, session persistence, refresh rotation" are product decisions. This record
keeps that ruling the way 0027 did. Nothing changes until a product runs a generator, the template
still ships `NoIdentities`, and `crates/identity` gains nothing.

### What fishing has, checked against its code

The owner described fishing's auth from memory. Checked against the module (`auth/`,
`refresh_tokens/`, the entities and `config`), the description is mostly right. Where it differs,
the code below is what the port starts from, not the description.

- **argon2id with dummy-hash timing.** The dummy-hash timing is real: `login` verifies against
  `password::dummy_hash()` when the email is unknown, and only then checks whether the user
  exists, so a miss costs the same as a wrong password. The hashing itself lives in fishing's
  `common::password`, which is not in the copy this record was written from, so **the argon2
  variant and its parameters are unverified**. The port checks them, and doesn't inherit them on
  trust.
- **HS256 15-minute JWTs.** Right. `Header::default()` and `Validation::new(HS256)` are used.
  Fifteen minutes is the shipped default (`access_token_ttl_seconds = 900`), and it's
  configurable. `iss` and `aud` are both the constant `fishing-api`, and `sub` is the user's
  `i32` id serialized as a string. `jti` is a UUID that nothing reads back.
- **Hashed, rotating refresh-token families with reuse detection and a grace window.** Right, and
  well commented. The token is 32 random bytes, base64url-encoded. The row stores its SHA-256.
  Rotation revokes the presented row and mints a successor in the same `family_id`. If a revoked
  token comes back, the whole family is revoked, unless the token was revoked within
  `refresh_grace_seconds` (default 10) **and** the family still has a live member. Three things
  the description leaves out, which the port fixes:
  1. **Rotation is a read followed by an unconditional update**, so it is not atomic. Two
     refreshes that both read the row before either one revokes it both pass the "revoked?"
     check, and both mint a live successor. Neither sees reuse. The grace window was built for
     concurrent refreshes, but this race skips it entirely.
  2. **`refresh` never checks the user.** `login` filters on `.active()` (`deactivated_at_utc`),
     but `refresh` doesn't look at the user row. A deactivated account keeps refreshing until
     its refresh token expires (30 days by default).
  3. **The refresh token is in the response body too.** `AuthResponse` carries `refresh_token`
     next to `access_token`. So on the web it isn't only in the HttpOnly cookie: page script can
     read it from the body. That serves native clients, which have no cookie jar, but it undoes
     the cookie's main point in a browser.
- **An HttpOnly SameSite=Lax cookie scoped to the AuthService path.** Right: the cookie is
  `refresh_token`, `Path={API_PREFIX}/auth.v1.AuthService`. Two details matter for the port.
  `Secure` is set only when `base_url` is https. And the cookie is persistent:
  `Max-Age` equals the refresh TTL (30 days). ADR 0029's cookie is the reverse: `__Host-`,
  always `Secure`, `SameSite=Strict`, `Path=/`, and no `Max-Age`.
- **What it lacks.** The four gaps the owner named are confirmed as far as the copy shows:
  - **No email verification.** `register_user` says so, and deliberately leaks "already
    registered" until verification exists.
  - **No password reset.** `AuthService` has only `Register`, `Login`, `Logout` and `Refresh`.
  - **No rate limiting** in any file in the copy. The middleware layer wasn't in the copy, so
    this is unverified rather than disproved.
  - **No access-token revocation.** `logout` says so: the JWT stays valid until `exp`.

  Logout also revokes only the presented token, not its family. A comment in `logout` says "a
  password change" ends a session, but no password-change code is in the copy.
- **Schema facts that don't carry over.** `users.id` is a serial `i32`, so `sub` reveals how
  many accounts exist and can be counted. `users.email` is a plain unique column. Login trims
  the address, but nothing in the copy lowercases it, so whether `A@x` and `a@x` are one account
  is unverified. fishing is on sea-orm 2.0 (`#[sea_orm::model]`, `BelongsTo`, builders), and the
  template is on 1.1. The port is a re-expression of the logic, not a file copy.

The fishing findings above (the rotation race, `refresh` ignoring deactivation, the refresh token
in the body) are defects in fishing as well. Fixing fishing is not part of this record.

### Google, as its documentation states it (fetched 2026-11-14)

- **The ID token.** Verify it against the JWKS at `https://www.googleapis.com/oauth2/v3/certs`,
  cached as `Cache-Control` says. Check that `aud` is one of our client IDs, that `iss` is
  `accounts.google.com` or `https://accounts.google.com`, and `exp`. Key users by `sub`, never
  by email.
- **Email authority.** If `email_verified` is true and the token has an `hd` (a Workspace
  domain), or the address ends in `@gmail.com`, Google is authoritative for that address.
  Otherwise, linking to an existing account needs a separate challenge.
- **Web.** Google Identity Services (GIS) returns an ID token. Its authenticity is checked with
  a `g_csrf_token` cookie that must equal the body field, or with a nonce. No client secret is
  needed.
- **Android.** Credential Manager returns an ID token.
- **Desktop.** Uses the Desktop client type, PKCE and a loopback redirect
  `http://127.0.0.1:<port>`. The client secret is optional. Custom URI schemes and OOB are not
  supported.
- **TUI.** Whether Google's device flow allows the `openid email profile` scopes is
  **unverified**. No part of this record depends on the answer.
- **Access tokens.** Google's access tokens are not JWTs meant for our API, and we never verify
  one.
- **iOS.** The App Store requires Sign in with Apple in any app that offers Sign in with Google.

## Decision

**`cargo xtask add-auth-accounts <service> [--web] [--google]` makes one service the product's
token issuer.** That service owns user accounts and password and Google identities, signs its own
ES256 access JWTs, and keeps refresh families in its database. Handlers stay unchanged: they call
`ctx.principal()?` and get the user's id as the subject, whichever login produced the token. Like
`add-auth-oidc`, nothing exists in a product before the generator runs.

### The account model

One user, many ways in. A login method is an **identity**, keyed by `(provider, subject)`, and a
password is just one provider.

```sql
CREATE TABLE users (
    id                 uuid PRIMARY KEY,           -- UUIDv7, minted by the service; the JWT `sub`
    email              text COLLATE "C" NOT NULL,  -- Rust canonical form, for identity and mail
    email_verified_at  timestamptz,                -- NULL until proven (mail link, or Google authority)
    display_name       text NOT NULL DEFAULT '',   -- `name` in /auth/session
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz,
    deactivated_at     timestamptz                 -- checked at login AND at refresh
);
CREATE UNIQUE INDEX users_email_key ON users (email);

CREATE TABLE identities (
    id             uuid PRIMARY KEY,
    user_id        uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    provider       text NOT NULL,                  -- 'password' | 'google'
    subject        text NOT NULL,                  -- Google `sub`; for 'password', the user id
    credential     text,                           -- argon2id PHC string, password only
    email_at_link  text,                           -- what the provider said when linked; never a key
    created_at     timestamptz NOT NULL DEFAULT now(),
    last_used_at   timestamptz,
    UNIQUE (provider, subject),
    CHECK ((provider = 'password') = (credential IS NOT NULL))
);
CREATE UNIQUE INDEX identities_one_per_provider ON identities (user_id, provider);

CREATE TABLE refresh_tokens (
    id              uuid PRIMARY KEY,
    family_id       uuid NOT NULL,
    user_id         uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash      bytea NOT NULL UNIQUE,         -- SHA-256 of the opaque token
    created_at      timestamptz NOT NULL DEFAULT now(),
    expires_at      timestamptz NOT NULL,
    revoked_at      timestamptz,
    revoked_reason  text                           -- rotated | logout | reuse | reset | signout_all | deactivated | password_change
);
CREATE INDEX refresh_tokens_family ON refresh_tokens (family_id) WHERE revoked_at IS NULL;
CREATE INDEX refresh_tokens_user   ON refresh_tokens (user_id)   WHERE revoked_at IS NULL;
CREATE INDEX refresh_tokens_expires ON refresh_tokens (expires_at);         -- the sweeper's range; RT-125

CREATE TABLE one_time_tokens (                     -- email verification and password reset
    id          uuid PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    purpose     text NOT NULL,                     -- 'verify_email' | 'reset_password'
    token_hash  bytea NOT NULL UNIQUE,
    email       text NOT NULL,                     -- the address it was sent to
    expires_at  timestamptz NOT NULL,
    used_at     timestamptz
);

CREATE TABLE outbound_email (                      -- the outbox; see "Outbound email"
    id          uuid PRIMARY KEY,
    recipient   text NOT NULL,
    template    text NOT NULL,
    payload     jsonb NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    sent_at     timestamptz,
    attempts    integer NOT NULL DEFAULT 0,
    last_error  text,
    claimed_until timestamptz                -- sender's lease; RT-90 amendment
);
```

These choices differ from fishing:

- **`users.id` is a UUID, not a serial.** `sub` then reveals nothing about how many accounts
  exist. It's also already a string, which removes fishing's whole
  `serialize_i32_as_string` workaround.
- **Email identity is canonicalised in Rust:** trim, Unicode NFKC, full `to_lowercase()`, then
  NFKC again, validating the result. Full casefold is deliberately not used. The resulting
  canonical form is stored in `users.email`, with byte-equality uniqueness and plain equality
  for every lookup; PostgreSQL `lower()` is not involved.
  The email is not the user's key. Google identities are found by `sub` alone; `email_at_link`
  records what that provider said. Products wanting several accounts per address can drop
  the unique index; that is their decision.
- **At most one identity per provider per user.** Linking a second Google account to the same
  user is rejected in v1, and a later record can lift it.
- **A user always keeps at least one identity.** Unlinking the last one is refused in code, not
  in the schema.

**Where it lives.** ADR 0003: entities and migrations live in the owning service. The generator
writes the migrations into the service's migrations module, which is applied at boot under the
advisory lock. It also writes the sea-orm 1.1 entities and the store implementation. The
generator refuses a service without a database: run `add-database` first, as `new-migration`
already requires. Everything with no entity in it goes in a new crate, **`crates/accounts`**,
embedded in `tools/xtask` and checked for parity the way `crates/oidc` is (ADR 0027):

- the token signer;
- the refresh-family state machine, written against a store trait the service implements;
- password hashing;
- Google ID-token verification;
- the rate limiter;
- the mailer trait.

The dev profile optimises `argon2` and its `blake2` core at level 3, retaining production
parameters and the service's 5 s request deadline. Unoptimised hashing queues concurrent test
requests past that deadline on loaded runners (RT-91). `cli new` removes these overrides with
the accounts crate; `add-auth-accounts` restores missing entries without replacing a product's
explicit settings. GPUI profile changes leave password overrides alone.

Expired rows are deleted by a periodic in-process task (see "Expired rows, as built for RT-125"):
refresh tokens and one-time tokens by the sweeper, sent mail by the outbox sender. fishing never
deletes any of them.

### The token issuer

**The service signs ES256 access JWTs.** HS256, as in fishing, was rejected for three reasons:

- **The existing verifier refuses HMAC on purpose.** `crates/oidc` refuses HS\* outright,
  because with a public JWK as the "secret" HMAC is the classic key-confusion attack (ADR 0027).
  Accepting HS256 would mean a second verification path, with a shared secret, in the one crate
  whose job is to keep that out.
- **Every other service would hold the signing key.** With a symmetric key, any service in the
  product that verifies a token can also mint one. With a key pair, other services and workers
  verify from the published JWKS and can't sign.
- **Rotation is already built for key pairs.** The JWKS cache with refetch on an unknown `kid`
  is what `crates/oidc` already does for Pocket ID, and it is the rotation story for free.

ES256 rather than EdDSA or RS256. All three are in `ALLOWED_ALGORITHMS`. RSA keys and signatures
are large and add nothing here. ES256 is the most widely supported JOSE public-key algorithm if
anything outside Rust ever has to verify one. jsonwebtoken 11 on `aws_lc_rs`, already in the
workspace, signs it with no new crypto dependency.

**Claims:**

- `iss` = `[auth] public_url`.
- `aud` = `[auth] audience`, which defaults to the public URL.
- `sub` = `users.id`.
- `iat`, and `exp` = `iat` + `access_token_ttl_seconds` (default 900).
- `jti`.
- The `kid` header is the key's RFC 7638 JWK thumbprint.

There is no email, name or role claim. Roles arrive with RT-62, and that record decides whether
they ride in the token or are looked up per request.

**Key management.**

- `[auth.issuer] signing_key` is a secret: a PKCS#8 PEM P-256 private key, supplied through the
  settings loader's existing `APP__AUTH__ISSUER__SIGNING_KEY_FILE` indirection, the same as
  0029's `cookie_key`. It's generated with
  `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256`.
- `[auth.issuer] published_keys` is a list of public PEMs that are published and accepted but
  never used to sign.
- `kid` is derived from the key, never configured, so a `kid` can't name the wrong key.
- A missing, unparsable or non-P-256 key → `settings::Error::Invalid` naming the field, at load.
  The generator never generates a key: a key is a deployment secret, and a generator that wrote
  one would break [ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)'s deterministic replay.

**Rotation is three deploys:**

1. Add the new public key to `published_keys`, and wait at least one verifier refresh interval
   (15 minutes, `Timing::refresh_interval`).
2. Make the new key the `signing_key`, and move the old public key into `published_keys`.
3. After `access_token_ttl` plus the verifier's 30-second leeway, remove the old key.

Step 1 isn't strictly needed: verifiers refetch on an unknown `kid`. But that refetch is
rate-limited to one per 30 seconds, and the rotation shouldn't depend on winning that window.
Replicas mid-rollout sign with different keys, and both are published, so a rolling deploy is
safe at every step. Automatic rotation and keys in the database are not in v1.

**How the existing verifier accepts the product's own tokens.** There is still one
`VerifyCredential`, and handlers don't see a difference. `crates/oidc` gains two small things:

- **`Verifier::local(config, keys)`**, which gets its keys from an in-process key set instead of
  fetching them. The issuing service uses it with its own public keys. It does no network I/O,
  and can never answer `Unavailable`. Every other check is the existing code, unchanged: the
  algorithm allow-list, `crit`, `kid`, `iss`, `aud`, `exp`/`nbf` with 30 s leeway, and a non-empty
  `sub`.
- **An optional `jwks_uri` on `oidc::Config`**, which skips discovery. Other services in the
  product verify the issuer's tokens with the ordinary fetching verifier, pointed at the
  issuer's **`GET /.well-known/jwks.json`**. The issuer does not publish an
  `openid-configuration`. That document declares an OpenID provider (authorization endpoint,
  response types, ID tokens), and claiming to be one we aren't is a lie that third-party tooling
  would act on.

### Refresh families, and the 0029 contract kept

The family logic is fishing's, moved into `crates/accounts` against a store trait, with the three
fixes from the context section:

- **Rotation is a conditional update.** The presented token is spent with
  `UPDATE refresh_tokens SET revoked_at = now(), revoked_reason = 'rotated' WHERE id = $1 AND
  revoked_at IS NULL`. If that touches zero rows, the request lost a race, and it goes through
  the grace-window check exactly as a token found already revoked would. Two concurrent
  refreshes can no longer both rotate silently.
- **Reuse detection and the grace window are fishing's rule.** A revoked token, presented
  again, is accepted only if it was revoked within `refresh_grace_seconds` **and** its family
  still has a live member. Then it gets another successor in the same family. Otherwise the
  whole family is revoked (`reuse`), and the caller gets the same 401 as for an unknown token.
- **Outside the grace window, a family is one lineage** (amended 2026-11-14 after the slice 1
  security review). When a rotation wins, it also revokes every *other* live member of the
  family that is older than the grace window, with the reason `superseded`. The window applies
  only to `rotated`, so a `superseded` token that comes back is reuse and sweeps the family.
  Successors issued inside the window are allowed for exactly one window, and after that only
  the newest lineage survives.

  The reason is the fork attack. Fishing's rule alone lets a replay inside the window fork a
  second lineage that reuse detection never sees. Say the victim rotates A→B, and a thief
  replays a copy of A nine seconds later and gets C. Or the thief uses A just before the
  victim's scheduled refresh, so the victim's A lands in the window. Either way, both parties
  then present only their own unspent token, no spent token ever comes back, and each rotation
  renews the refresh TTL. So the thief keeps access for as long as they keep refreshing. With
  the rule, whichever party refreshes first after the window supersedes the other, whose next
  refresh is reuse. Within one access TTL of normal use, at most one lineage survives any grace
  event.

  A legitimate client is unaffected. The losers of a race it ran with itself are orphaned (a
  browser keeps only the last `Set-Cookie`, and a native client stores one token), and only the
  token it kept is presented again.
- **Refresh checks the user.** A deactivated user is refused, and their live families are
  revoked (`deactivated`).
- **fishing's settings validation is ported with its rules:**
  - `access_token_ttl_seconds` must be greater than the verifier's leeway, which is 30 s here,
    not jsonwebtoken's 60;
  - `refresh_token_ttl_seconds` must be greater than the access TTL;
  - `0 ≤ refresh_grace_seconds < access_token_ttl_seconds`;
  - and two upper bounds that fishing lacks (amended 2026-11-14 after the slice 1 security
    review): `access_token_ttl_seconds ≤ 3600` (1 h) and `refresh_token_ttl_seconds ≤
    31536000` (365 d). An access token can't be revoked, so its TTL is also how long a logout,
    a password reset or a deactivation takes to bite. A value meant as minutes but written in
    seconds would quietly turn all three into no-ops for days. Both bounds are checked first,
    so no other rule does arithmetic on a value that could overflow.

**The web contract stays 0029's, byte for byte where the SPA can see it.** `__Host-session` is
still `HttpOnly; Secure; SameSite=Strict; Path=/`, with no `Max-Age`, sealed with AES-256-GCM
under `[auth] cookie_key`. What it seals changes: it was the IdP's refresh token, and now it is
our own opaque refresh token. The four routes behave as follows:

| Route | 0029 (OIDC) | 0031 (own issuer) |
|---|---|---|
| `GET /auth/login` | 302 to the IdP | Serves the sign-in page (below) |
| `POST /auth/session` | Refresh grant at the IdP; `name` from userinfo | Rotate the family in the DB; mint our JWT; `name` from `users.display_name` |
| `POST /auth/logout` | Clear cookie; best-effort RFC 7009; `end_session_endpoint` | Clear cookie; revoke the **family**; `end_session_endpoint: null` |
| CSRF | `Sec-Fetch-Site`/`Origin` check | Same middleware, on every state-changing POST |

**The cookie stays 0029's browser-session cookie in v1** (decided 2026-11-14): no `Max-Age`, so
closing the browser signs the user out, even though the refresh row would live for
`refresh_token_ttl_seconds`. Consumer users expect to stay signed in, and fishing's cookie lasted
30 days. **"Remember me" is an opt-in follow-up:** a checkbox on the sign-in page that sets
`Max-Age` to the refresh TTL for that session only. Changing the default is left to that
follow-up and the product, not this record.

The response bodies are unchanged: `{access_token, expires_in, name}` and
`{end_session_endpoint}`. So `apps/*/shells/web/src/auth.rs` is unchanged, including the Web
Locks serialisation. Two things change in how 0029 was argued:

- **0029's accepted risk is closed, for callers that share the cookie jar.** A caller that races
  the lock with the same cookie (a second tab, a request fired outside the SPA's lock) now lands
  in the grace window instead of being signed out, and the browser keeps only the newest token.
  A caller that keeps its **own** copy of the session's token does not get that: under the
  supersede rule above, two holders of one family are both signed out at the first refresh after
  the window, because a second legitimate holder and a thief cannot be told apart. A client keeps
  one stored token per session, refreshes it under a lock shared by everything that uses it, and
  re-reads it before each refresh.
- **0029's rejected option is taken.** It rejected a server-side session table because it would
  have needed a database. This mode needs one anyway, for the accounts.

0029's code is reused. The cookie codec (`oidc::bff::cookies`) and the CSRF middleware
(`oidc::bff::csrf`) become public API of `crates/oidc`'s `bff` feature, and `crates/accounts`
depends on them. Nothing is copied.

**The sign-in page.** `GET /auth/login` serves one small server-rendered page from the service:
a password form, a registration form and, with `--google`, the Google button. That's how the SPA
stays unchanged: it already links to `/auth/login` and calls `/auth/session` on load. A product
restyles the page by editing the generated template. **The service draws the sign-in UI, not
the SPA** (decided 2026-11-14). GIS then runs on a page the service controls, and a product that
later wants the forms inside its SPA can move them without changing a route.

Each form posts same-origin, so it passes the 0029 CSRF check:

- `POST /auth/password/login`
- `POST /auth/password/register`
- `POST /auth/password/forgot`
- `POST /auth/password/reset`
- `POST /auth/google`

On success the response sets `__Host-session` and sends a 303 to `/`.

**Native shells** have no cookie jar, so they use a Connect service, `auth.v1.AuthService`, with
`Register`, `Login`, `SignInWithGoogle`, `Refresh`, `Logout`, `RequestPasswordReset`,
`ResetPassword`, `VerifyEmail`, `ChangePassword` and `SignOutEverywhere`. These return the refresh token **in the body** and never set a
cookie. The `/auth/*` routes do the reverse: cookie only, never the body. Each path has exactly
one way to carry the credential, so fishing's body-and-cookie overlap can't recur. The service's
public-method test (`services/<svc>/tests/api/auth.rs`, `PUBLIC`) gains every `AuthService`
method except `ChangePassword`, `SignOutEverywhere` and `LinkGoogle`, which require a principal
(`PROTECTED`). `Logout` is public
because the refresh token it revokes is the proof, and it has to work after the access token has
expired.

### Expired rows, as built for RT-125

The task the account model promised. `auth/sweeper.rs` runs every `[auth.sweeper]
interval_seconds` (an hour; 60..=86400), first after a minute at most, so a service that restarts
often still sweeps. A row goes when everything it records is older than **`retention_seconds`**
(a week by default, 86400..=31536000; `batch_size` 1000, 100..=10000):

| Table | Deleted when |
|---|---|
| `refresh_tokens` | `expires_at` is before the cutoff, `revoked_at` is null or before it, **and the family has no live member** (no row with `revoked_at IS NULL` and `expires_at` after the cutoff: a family stays live until the retention after its last unrevoked member expires) |
| `one_time_tokens` | `expires_at` or `used_at` is before the cutoff |
| `outbound_email` | not by the sweeper: the sender deletes a sent or given-up row seven days after it was queued, in every pass (RT-90) |

The cutoff is `now - retention`. Rows are deleted by `DELETE … WHERE id IN (SELECT … LIMIT
batch FOR UPDATE SKIP LOCKED)`, each statement its own transaction, at most 100 statements a
table a pass. A first run on a table that never had a sweep takes passes, not one long lock.
Replicas run the same task with no coordination: `SKIP LOCKED` gives each its own rows, and a
pass over `refresh_tokens` reads an index range and probes `refresh_tokens_family`, while one over
`one_time_tokens` (no index) is a sequential scan of a table held to about the retention. An advisory lock was rejected because a
session lock on a pooled connection belongs to the pool, not to the task.

**Why reuse detection survives.** Reuse detection reads a *spent* row. Deleting one makes that
token *unknown*, which is refused with the same answer and revokes nothing, so the question is what
a deleted row was still protecting:

- **No live token is touched.** A live member has `revoked_at IS NULL` and `expires_at > now`.
- **The grace window never reaches a deleted row.** It needs a row spent within
  `refresh_grace_seconds` (under the access TTL) of now. A deleted row was spent at least the
  retention ago, and the retention's floor of one day is what holds that under clock skew.
- **While a family is live, none of its rows is deleted, however old.** `refresh()` checks
  revocation before expiry, so a spent token presented after its own expiry is still reuse (as
  above). That is what lets the supersede rule's promise hold against a thief who keeps rotating:
  the victim's copy is a spent row of a live family, and when the victim returns, even after the
  token's expiry plus the retention, it revokes the family and signs the thief out. Sweeping such a
  row would make that return an unknown token that revokes nothing. So a spent row goes only when
  nothing of its family can be rotated any more.
- **A dead family's rows hold nothing.** A family is dead once its last unrevoked member expired
  more than the retention ago. A rotation needs a token it finds unrevoked and unexpired, and the
  retention (a day at least) is far longer than a rotation takes, so a dead family stays dead.
  (Liveness is judged against the cutoff, not `now`: against `now`, a rotation that found its token
  live just before expiry could commit its successor after the sweep had judged the family dead,
  and the victim's old row would go.) A replay of one of its rows revokes nothing either way; the
  only loss is the `warn`. A row goes at the latest of its expiry plus the retention, its
  revocation plus the retention, and its family's death (a family with no unrevoked member, after a
  terminal write: a logout, a reset, "sign out everywhere", a password change or a deactivation,
  is dead at once).

The one thing lost is the alarm for a token of a dead family replayed more than the retention after
it expired.

**What an active family costs.** Nothing caps a family's life: every rotation mints a successor
that expires a full `refresh_token_ttl_seconds` later, so a session used often enough never dies.
It keeps **one row per refresh for as long as it lives** (a client refreshing at the 15-minute
access TTL: about 35 000 rows a year) and all of them go the retention after the session's last
token expires or is revoked. The row count is bounded by the sessions, not by the retention. A
pass's first statement reads the index from the oldest expiry and probes every such row old enough
to qualify before it reaches a deletable one, one index probe each: with 450 000 of them above
5 000 deletable rows that statement took 1.6 s (warm cache; every statement did, 1.3 to 1.7 s,
before the high-water mark below), and a pass that finds nothing deletable still pays it once. The
pass carries the largest `expires_at` it deleted and starts each later statement there, so the
rest of the pass walks the index once (1 to 22 ms a statement in the same measurement); a row
`SKIP LOCKED` passed over below the mark waits for the next pass. An absolute family lifetime
would bound the table and the pass; it signs users out, so it is a product decision and not made
here (open question for RT-125's owner).

**The retention's floor is a day, not a taste.** The reset-mail cap counts one-time tokens minted
in the last hour by `id`, on replica clocks that are only assumed to agree, so a row must outlive
that window by a wide margin or the sweeper would raise the cap. The same floor keeps the grace
window clear.

**Indexes.** `refresh_tokens (expires_at)` is added to the accounts migration: the table gains a
row per refresh, and without it every pass would scan all of them. The `refresh_tokens_family` partial index serves the live-member check; both plans use their
index (EXPLAIN on 1M rows). This is an edit of the generator's one migration (as RT-90's
`claimed_until` was), and nothing back-ports it: a product generated before this change has no
sweeper at all (`sweeper.rs` is generated code, and is not added to an existing service), so porting
it means adding the file and a **new** migration with `CREATE INDEX CONCURRENTLY
refresh_tokens_expires ON refresh_tokens (expires_at)`. `one_time_tokens (user_id)`, deferred by the
slice 4 design "to revisit with the sweeper", is **still not added**: the sweeper never looks a
row up by user, the cascade from `users` has nothing to cascade (an account is deactivated, not
deleted), and the statements that do filter by user are the spend of a user's unused links at a reset, a
password change or a deactivation (rare), the sender's supersede of older reset links on **every
delivered reset mail**, and the registration's replacement of an unverified account's verify link.
Each is one sequential scan of `one_time_tokens` (56 ms at 200 000 rows), over a table the sweeper
now holds to about the retention of links; the same scan is what a sweeper pass costs, once an
hour. Add `CREATE INDEX CONCURRENTLY` on `(user_id)` when a measurement says that scan matters.

Each pass logs, at `info`, how many rows each table lost, and at `debug` when there was nothing.
A failing table is logged at `warn` and does not stop the other. Native clients for the issuer,
the other item RT-125 was opened for, are a later change.

### Sign in with Google

Every platform ends the same way: the client gets a **Google ID token** and hands it to the
service once (`POST /auth/google` on the web, `SignInWithGoogle` from a native shell). The service
verifies it, resolves the user, and starts one of *our* refresh families. From then on the user
holds our tokens, and the Google token is never presented to our API again. Google access tokens
are never requested for our API and never verified.

**Verification** is in `crates/accounts`, and reuses `crates/oidc`'s key cache through the new
`jwks_uri` option, pointed at `https://www.googleapis.com/oauth2/v3/certs`. It checks:

- `alg` RS256;
- a known `kid`;
- `aud` ∈ `[auth.google] client_ids`;
- `iss` ∈ {`accounts.google.com`, `https://accounts.google.com`};
- `exp`;
- a non-empty `sub`;
- on the web, the nonce (below).

The existing `Config` holds one issuer string and one audience, and Google needs two of one and
several of the other. So the Google verifier is a thin wrapper around the shared key cache, not a
second `Verifier` configuration. **The key cache learns `Cache-Control: max-age`.** When the
response has it, the cache uses it as the refresh interval, clamped to
`[min_refetch_interval, 24 h]`. When it doesn't, the cache keeps today's fixed 15 minutes. That
is what Google's documentation asks for, and it is harmless for Pocket ID.

**Per platform:**

- **Web (v1).** GIS in its JavaScript-callback mode, on the sign-in page.
  - `GET /auth/login` mints a nonce, seals it into the existing `__Host-login-flow` cookie
    (`SameSite=Lax`, `Max-Age=600`, as in 0029), and renders it into the GIS initialisation.
  - The page posts the returned credential same-origin to `POST /auth/google`.
  - The service checks the token's `nonce` against the flow cookie, and the 0029 CSRF check
    applies as usual.

  This picks the nonce over GIS's redirect mode with `g_csrf_token`. In redirect mode, Google's
  page POSTs cross-site to our `login_uri`, which fails the `Sec-Fetch-Site` rule by design. That
  route would need its own exemption and its own double-submit check. The callback mode keeps a
  single CSRF rule for every POST. Needs only the **Web client ID**, and no secret.
- **Android (follow-up phase).** Credential Manager returns an ID token, which goes to
  `SignInWithGoogle`. Google's Android documentation has the app pass the *Web* client ID as the
  server client ID, so the token's `aud` is the Web client ID. An **Android client ID**, bound to
  the package name and signing certificate, must also be registered. **This is from Google's
  Android guide as remembered, not from the 2026-11-14 fetch. Verify it before the Android phase
  is built.** If `aud` turns out to be the Android ID, it goes in `client_ids` too.
- **Desktop (follow-up phase).** The 0028 `oauth2` machinery, pointed at Google with a
  **Desktop client ID**: PKCE, and a loopback redirect to `http://127.0.0.1:<ephemeral port>`.
  Custom schemes and OOB are not supported by Google and not attempted. The desktop exchanges the
  code at Google's token endpoint itself, takes the `id_token` from the response, and sends it to
  `SignInWithGoogle`. Google calls the Desktop client secret optional. If a product sets one, it's
  shipped in the binary and treated as public. The service never sees it. The Desktop client ID
  goes in `client_ids`.
- **TUI: password only** (decided 2026-11-14). Whether Google's device flow allows
  `openid email profile` is unverified. Nobody builds TUI Google until that is checked, and the
  TUI never falls back to a loopback browser flow, which a headless terminal can't complete.
- **iOS: password only** (decided 2026-11-14). The App Store requires Sign in with Apple in any
  app that offers Google. **Sign in with Apple gets its own record** when a product needs Google
  on iOS, because it brings its own constraints: private-relay emails, the name sent only on the
  first sign-in, and a client secret that is a JWT expiring every six months.

**Linking rules**, in order:

1. **`(google, sub)` exists** → that user. `email_at_link` is refreshed. The user's email is never
   changed by Google.
2. **No identity, and Google is authoritative for the email** (`email_verified` and either an `hd`
   or an `@gmail.com` address):
   - no user with that email → create the user with the email verified, and the Google identity;
   - a user with that email whose email is **verified** → link Google to that user;
   - a user with that email whose email is **unverified** → link, mark the email verified,
     **delete that user's password identity, and revoke all its refresh families**
     (decided 2026-11-14). All of this happens in one transaction with the link.

     This last rule defeats the pre-account-takeover attack. An attacker registers
     `victim@gmail.com` with a password they know and never verifies it. When the real owner
     arrives through Google, linking would otherwise hand the attacker a working password into
     the victim's account, and any session the attacker already holds. The cost is that a
     legitimate user who registered and never verified loses that password, and can set a new
     one through password reset. The rule applies whatever `require_email_verification` says.
3. **No identity, and Google is not authoritative:**
   - no user with that email → create the user, with the email **unverified**;
   - a user with that email → **refuse to link here**. The response says to sign in with the
     existing method and link Google from the signed-in account, which is the "separate
     challenge" Google's guidance asks for. `POST /auth/google/link` (and a `LinkGoogle` RPC)
     takes an ID token and requires a principal.
4. With `[auth.google] hosted_domains` set, only tokens whose `hd` is in that list are accepted at
   all.

**What's configurable** (`[auth.google]`, present only with `--google`):

- `client_ids`, required and non-empty: every `aud` the service accepts.
- `web_client_id`: the one the sign-in page renders, which must be in `client_ids`. It's
  required when `--web` is also given.
- `hosted_domains`: default empty, which means any.
- `allow_signup`: default `true`. `false` means Google can only sign in to or link existing
  accounts.

**Client IDs a deployment needs:**

| | Web client | Desktop client | Android client |
|---|---|---|---|
| v1 (web) | ✓ | — | — |
| Desktop phase | ✓ | ✓, in the desktop shell's config | — |
| Android phase | ✓ | — | ✓, registered; probably not in `aud` (verify) |

Each one is a separate OAuth client in the product's own Google Cloud project, created by the
product owner. The template ships none.

### The gaps fishing has: decided

- **Email verification: in v1.** Registration writes the user with `email_verified_at = NULL`
  and queues a `verify_email` one-time token. One-time tokens are 32 random bytes, stored as
  their SHA-256, single use, and valid for 24 h. Following the link sets `email_verified_at`.
  Once verification exists, **registration answers the same way** whether or not the address is
  taken: "check your mailbox". An already-registered address gets a "someone tried to register
  with your address" mail instead. That closes the enumeration fishing left open on purpose
  "until email verification exists".
- **A verification link proves the mailbox, and the password proves the person** (amended
  2026-11-14 after the slice 2 security review, #110 F2). Two rules together:
  1. **Following the link needs the account's password.** `VerifyEmail` (and the web slice's
     verification page) takes the token *and* the password the account was registered with.
     A wrong password gets the same answer as a bad link and leaves the link usable. Without
     this rule, a stranger who registered the owner's address with a password of their own had
     the account verified by the owner's first click on the genuine mail, and then signed in to
     a verified account the owner went on to use.
  2. **An address nobody has verified can be registered again.** With
     `require_email_verification = true`, a registration for an address whose account is still
     unverified **can replace** it within the replacement budget: the new password wins, every
     session is revoked (`reset`), outstanding links are spent, and a fresh link goes out. The
     answer is the same "check your mailbox" even if replacement is silently suppressed.
     Nobody has proved that mailbox yet, so the earlier registrant has no better claim. The
     owner's successful, admitted replacement removes the stranger's password; see the
     [availability boundary](#replacement-availability-boundary).

  With `require_email_verification = true`, a pre-registered password is never verified by the
  owner, and never survives the owner's **successfully admitted replacement**. Registration
  returning uniform success is not proof that a replacement happened: an attacker who spends
  replacement capacity first can retain their credential for that window, as described in the
  amendment's [availability boundary](#replacement-availability-boundary). No sign-in is possible
  until verification. With `false`, an unverified account is a working account, so rule 2 does
  **not** apply: replacing its password would hand it to whoever registered last. That setting
  keeps the risk stated under it.
- **No sign-in before verification, by default** (decided 2026-11-14). The setting is
  `[auth] require_email_verification`, a boolean, **default `true`**.
  - **`true`:**
    - A password account with `email_verified_at = NULL` can't sign in, and gets no session from
      `Register`, `Login` or `/auth/password/login`. The answer is the same as for wrong
      credentials, plus a "check your mailbox" hint, so it doesn't reveal that the password was
      right.
    - Following the verification link, with the password, starts the first session.
    - **Refresh is refused too**, not only sign-in (amended after #110 F4): a session an
      unverified user started while the setting was `false` stops refreshing the moment it is
      switched on, and nothing is revoked, so verifying and signing in is the way back.
    - Accounts that Google is authoritative for are verified when they're created, so this never
      blocks them.
  - **`false`:**
    - An unverified password account can sign in, and registering a new address returns a
      session straight away, as fishing does.
    - The verification mail is still sent, and `email_verified_at` is still recorded, so linking
      rules and a product's own checks can still tell verified accounts from unverified ones.
    - The cost, stated so nobody switches it off without knowing: registration can no longer
      answer the same way for new and taken addresses (a new one gets a session, a taken one
      can't), so **address enumeration through registration comes back**. A pre-hijack account is
      also usable by its creator until the real owner arrives. The Google rule above still wipes
      it then, but nothing stops it before that.
  - The value is validated at load like every other `[auth]` key. The generator writes it
    explicitly into the service's config, so the choice is visible in the file.
- **Password reset: in v1.** `forgot` always answers the same way and queues a
  `reset_password` token (30 minutes, single use) only if the account exists. The response time
  doesn't depend on that, because the mail is queued, not sent inline. A successful reset does
  three things:
  - replaces the credential;
  - marks the email verified, since the user proved they control the mailbox;
  - **revokes every refresh family** of the user (`reset`).

  *Superseded in part by "Password reset, as built in slice 4b" below:* `forgot` queues a row for
  every address, and the sender, not the request, decides whether the account exists.
- **Outbound email: an outbox and a trait, in v1.** Handlers never talk to a mail server. They
  insert an `outbound_email` row **in the same transaction** as the token it carries. An
  in-process sender task drains the outbox with retries and backoff, through a `Mailer` trait in
  `crates/accounts`. This gives three properties:
  - a mail outage never turns into a slow or failed sign-in;
  - "forgot password" timing can't reveal whether an account exists;
  - a crash between commit and send loses nothing.

  **The outbox holds no secret** (amended after #110 F1). One-time tokens are at rest only as
  their SHA-256, and an outbox row that carried the link would undo that for anyone who can
  read the database. So a row names what the mail is for and whom it is for, and nothing
  else. The **sender** mints the token when it sends, stores its hash, and hands the raw token
  to the `Mailer` in the message. It exists only in memory between minting and sending. A
  failed send deletes the token it minted. A sent row's payload is redacted to `{}`, a row that
  reaches the attempt limit is redacted too, and both are deleted seven days after they were
  queued. Encrypting the payload under a key the database doesn't hold was the alternative. It
  was rejected because minting at send time is no harder, and it leaves no key to manage and
  no ciphertext to protect.

  Two implementations ship: **`LogMailer`**, which writes the message (link included) to the
  log, for development and the VM tests, and is **refused at load unless the environment is
  development or test**; and **SMTP through `lettre`** (decided 2026-11-14). SMTP was chosen over
  any one provider's HTTP API because every provider speaks it, so the product chooses its
  provider in configuration (`[auth.email]`: host, port, credentials, from-address), not in code.
  The `Mailer` trait leaves room for an HTTP transport later. `lettre` is taken on rustls with
  aws-lc-rs. Its TLS features must not unify into `reqwest`'s, which is ADR 0028's trap, and the
  `check-template` probes compile the telemetry exporter alongside it. A separate worker process
  is not needed in v1. The outbox table makes it a later move that needs no schema change.

  **SMTP amendment (2026-11-18, RT-64 slice 5).** Configuration explicitly selects log or SMTP;
  missing transport fails closed. SMTP requires STARTTLS or implicit TLS outside raw, explicit
  local/test profiles; plaintext additionally requires a loopback relay host. No downgrade or
  disabled certificate/hostname verification. Pair `username` with a redacted `password` supplied
  through `APP__AUTH__EMAIL__SMTP__PASSWORD_FILE`; committed password TOML is refused.
  `CA_PEM_FILE` optionally loads a public private-relay CA to augment public roots. Both use
  the module's ordinary `credentials.APP__AUTH__EMAIL__SMTP__PASSWORD` / `CA_PEM`, so systemd
  LoadCredential makes even root-owned inputs readable with DynamicUser. The loader reads each
  regular file once, at most 1 MiB; passwords are capped at 16 KiB. No `_path` aliases remain.
  Each delivery opens one connection. Lettre bounds TCP connect only; a Tokio deadline (default
  30 seconds) bounds DNS through DATA acceptance. A positive DATA reply is success: QUIT has an
  independent 250 ms cleanup timeout and its result is ignored. MIME-Version is emitted with
  UTF-8 text/plain. IDN domains become ASCII in headers/envelope; Unicode local parts require
  SMTPUTF8, with a distinct error if absent. EHLO and Message-ID use the sender domain.
  Errors are fixed strings, never server responses: those may echo the password or message.
  Permanent/transient refusals drive the sender's retry decision (RT-90 amendment below).
  VM tests retain explicit log delivery; localhost conversations cover plaintext, STARTTLS,
  implicit TLS, authentication and hostile/stalled relays.

  **Outbox amendment (2026-11-20, RT-90).** A pass claims up to 20 due rows in a short
  transaction with a `claimed_until` lease, commits, sends with **no transaction open**, and
  records each result in its own short transaction. Delivery is therefore **at-least-once**:
  a crash between the relay accepting a message and recording it resends that one row after
  the lease expires (at most one duplicate per crash per row), while a killed database session
  no longer rolls back every result in the batch and resends all of it. A permanent failure —
  a 5xx, an address `lettre` refuses, or a row this build cannot render — gives up after that
  one attempt and is redacted exactly like a row that used every retry. Address
  canonicalisation enforces RFC 5321's limits (local part 64 octets, domain label 63, total
  254), with the domain measured after IDNA as the sender measures it, so such an address is
  refused at registration instead of reaching the sender.
- **Rate limiting: in v1, in-process.**
  - **Token buckets** (`governor`) per client network and canonical email on registration
    and verification; login uses network admission and the failed-login budgets below.
  - **The client IP** is the socket peer unless `[auth.rate_limit] trusted_proxy_hops` (default
    0) says how many `X-Forwarded-For` hops to trust. Trusting the header by default would let
    any caller choose its own bucket.
  - **A concurrency bound on argon2.** A semaphore sized to the CPU count, because an
    unauthenticated endpoint that costs ~50 ms of CPU per request is a denial-of-service target
    before it's a guessing target.
  - **Limited requests** get `resource_exhausted` (429), which the client mapping already
    distinguishes.
  - **No persistent account lockout.** Exhausted login failure buckets temporarily refuse
    even correct passwords; the explicit availability boundary below is accepted.
  - **The limits are per replica**, so N replicas allow N times the budget. That's accepted for
    v1. A shared (Postgres or Redis) limiter is deferred. The exception is the reset-mail cap
    (slice 4b), which the sender counts in the database.

  **Rate-limit amendment (2026-11-16, RT-64 F5/R1).** Defaults are bursts replenished
  evenly over the period, independently for each operation and axis:

  | Operation | Per client network per minute | Per canonical email per minute |
  |---|---:|---:|
  | Login admission | 30 | — |
  | RegisterAccount admission | 10 | 5 |
  | VerifyEmail | 10 | 5 |
  | Refresh | 60 | — |

  **Security amendment (PR #115, fix rounds 3–4):** login checks **5 refused attempts/minute per
  (canonical email, client network)** and a **100 refused attempts/hour per-email backstop**
  before argon2, whatever the password. **Only an actually issued session releases reservations.**
  A correct password refused for verification or deactivation spends capacity just like a wrong
  password; errors and cancellation also spend it. Otherwise the budget would reveal whether a
  refused account's password matched. In-flight requests reserve both axes atomically, preventing
  concurrent oversubscription. A correct password
  does not bypass an already exhausted bucket. One attacking network cannot exhaust another
  network's five-attempt budget; distributed attackers can still exhaust the hourly backstop
  and temporarily deny the owner. This accepted boundary replaces the earlier global
  five-attempt login budget, not with a promise of unconditional owner availability.
  These remain token buckets: burst 100, replenishing one slot every 36 seconds, not a
  strict rolling-hour counter.

  Already-registered notices have a separate **1 per canonical address/hour** mail budget.
  Beyond it, skip the notice silently without changing the uniform registration response.

  Replacement registration has a separate **1 per resolved account per ten minutes** budget.
  First registration never spends it. These defaults allow ordinary retries while bounding
  anonymous password work, verification guesses and credential/mail churn. Ordinary admission
  returns the same `resource_exhausted` response regardless of account state. Email keys use the
  same validated Rust canonical value stored by account lookup; verification derives it from
  the token. Replacement keys instead use the resolved user UUID under the row lock.

  **Unicode identity amendment (PR #115, corrected in fix round 2):** Rust is the single source
  of truth: trim, NFKC, full Unicode `to_lowercase()`, then **NFKC again**, rejecting invalid
  results after the complete transformation. Lowercase can introduce decompositions, so the
  second NFKC makes the canonical address reusable as input. Capital J plus combining caron
  and precomposed small j with caron identify one account with one set of budgets; logging in
  with the exact stored or mailed value must work. Fixed-point regression coverage includes
  these forms, composed/decomposed accents, fullwidth, dotted I, Greek sigma and sharp s.

  **Full casefold is deliberately not used:** it would additionally equate final/nonfinal sigma
  and sharp s/ss, changing the chosen lowercase policy rather than repairing its normal form.
  PostgreSQL `lower()` can equate spellings Rust distinguishes (dotted I, contextual sigma),
  so it must never choose an identity. Store the single resulting canonical value, use a
  `COLLATE "C"` unique column and plain equality in registration, login, token and outbox paths.
  Equivalent canonical forms share admission regardless of request spelling or database locale;
  replacement admission remains keyed by the resolved user UUID under its row lock. The unshipped
  existing migration is updated in place and remains plain SQL (owner decision 2026-11-15).

  **Replacement exhaustion silently suppresses replacement**, by owner decision: return the
  ordinary uniform registration response, without replacing credentials, revoking sessions,
  spending links or queuing mail. A replacement-only 429 would reveal account state, while
  spending the restrictive replacement budget on first registration would throttle the owner
  too. Hashing still precedes the account lookup; allowed and suppressed replacements execute
  the same sequence of SQL round trips, with conditional writes, under the account row lock.
  Timing regression coverage compares their hashing cost; this is not a promise of constant
  database/network latency.

  <a id="replacement-availability-boundary"></a>

  **Availability boundary:** an attacker who consumes replacement capacity first wins that
  window. The limiter cannot prioritize a mailbox owner before mailbox proof. Once the owner
  successfully reclaims the account, suppressed replacements preserve its credential and link,
  and independent verification capacity lets the owner verify even after registration admission
  is exhausted. The R1 regression proves this window, not unconditional owner priority.

  Each operation/axis tracks at most **10,000 fixed-size hashed keys** (also the maximum allowed
  configuration, reduced from one million to bound mutex-held scan latency). Before overflowing
  a new key and during periodic sweeps, reclaim fully refilled, unreserved keys. After scanning,
  remember governor's earliest full-refill instant and skip further scans until then; completions
  re-arm the deadline when a pinned slot becomes reclaimable. Repeating untracked clients thus
  take constant-time overflow checks between deadlines, not whole-table scans per request.
  Individual scans remain bounded O(max_keys); active debt is never evicted.
  At capacity, new keys share an operation-specific **overflow bucket**, not an unconditional
  rejection. Failure axes have separate bounded overflow buckets with their respective
  quotas and periods. Overflow shares capacity under attack; all budgets are per replica.
  (The reset-mail cap is not a bucket; see "Password reset, as built in slice 4b".)

  `[auth]` and `[auth.rate_limit]` reject unknown keys/tables; quotas and key capacity are bounded,
  `trusted_proxy_hops` in 0..=16 and `ipv6_prefix_length` in 0..=128 (default **/64**).
  Every IP-keyed axis uses the same client network; IPv4-mapped IPv6 is first mapped to IPv4.
  Default zero hops ignores X-Forwarded-For. Otherwise treat repeated lines as one comma-joined
  list and parse only the rightmost N entries, ignoring everything to their left. Select the
  Nth from the right. Missing, short or malformed trusted suffixes answer **400**, never fall
  back to a proxy bucket. Trusted entries accept bare IPs, bracketed IPv6 and socket addresses.
  The deployment must actually have the configured trusted proxies; missing peer metadata
  fails closed.

  Reject email raw input over **320 bytes before trimming or normalization**, bound the
  intermediate normalization and final canonical value (**254 bytes**), and reject names over
  **400 bytes** and passwords over **512 bytes** before other work. VerifyEmail rejects tokens
  over **64 raw bytes** before admission, hashing, database or argon2 work; issued tokens use
  43 base64url characters. Character policy remains unchanged. Argon2 hash, verify, dummy
  initialization and dummy verification run off the async
  worker, holding a CPU-count semaphore permit inside the blocking closure so cancellation
  cannot release capacity while work continues. VerifyEmail's address budget is reachable
  only with a live high-entropy link; its limited response is not an address-only oracle.

- **Logout and revocation: logout and "sign out everywhere" in v1. Access-token revocation
  deferred.**
  - **Logout** revokes the presented token's **whole family**, not one row as fishing does: that
    family *is* this device's session.
  - **"Sign out everywhere"** (`SignOutEverywhere`, principal required) revokes every family of
    the user.
  - **Deactivation, password reset and password change** revoke every family.
  - **Access tokens** stay valid until `exp` (15 minutes by default). Revoking them would need a
    per-request check against shared state (a `sessions_valid_after` on the user row, or a
    denylist) in *every* verifying service. That is deferred, explicitly. A product that can't
    live with 15 minutes shortens `access_token_ttl_seconds`.
- **Revocation, as built in slice 4a** (amended 2026-11-20, RT-64; the reset half is slice 4b's
  amendment):
  - **The credential guard.** `Store::insert` takes a `Guard`. A session a password check started
    (`Login`, `VerifyEmail`, and registration when it starts a session at once) is inserted only
    if, read under the user's row lock, the password credential is still the one that was
    checked (`IS NOT DISTINCT FROM`). Without it, a sign-in with the old password that was
    hashing while a change (or a reset) committed would insert a family **after** that write had
    revoked them all. Registration guards on the credential it has just written, so every
    session a password starts is guarded, with no exception (review of #125). A refused insert
    answers as any refused sign-in does.
  - **`ChangePassword`** (principal required) needs the current password, and a wrong one is
    charged to the **login failure budgets** keyed by the account's address, so a stolen access
    token buys no extra guesses. Its own admission is per client network
    (`change_password_ip`). A wrong current password is `permission_denied`, not
    `unauthenticated`: the access token is fine, and a client must not read the answer as "my
    session ended". With `require_email_verification`, an unverified account is refused the same
    way, before any budget or argon2, and again under the lock: no path mints a session for an
    unverified account while verification is required (#110 F4; review of #125, MEDIUM-1). In one
    transaction under the user's lock it replaces the credential only if it is still the one
    verified, revokes **every** family as `password_change` (the caller's included), spends
    unused `reset_password` links, inserts a **fresh family** for the caller and queues a
    `password_changed` notice (no token in it). Keeping the caller's family instead was rejected:
    the server cannot tell which family the access token came from, and keeping it would keep
    any stolen copy of its refresh token alive.
  - **`SignOutEverywhere`** (principal required) revokes every family as `signout_all`, the
    caller's included, and returns nothing. "Everywhere but here" is that followed by a sign-in.
  - **Deactivation** is `SqlStore::deactivate`, a store function with no RPC yet (RT-62): in one
    transaction it sets `deactivated_at`, revokes every family **eagerly** and spends every unused
    one-time token. Refresh and sign-in already refuse a deactivated user lazily, but a later
    reactivation would otherwise revive every family nobody refreshed meanwhile.
  - **A token revoked by one of these writes is not reuse.** `logout`, `reset`, `signout_all`,
    `deactivated` and `password_change` revoke a whole family or every family at once, so such a
    token coming back is refused as ended, without the (no-op) family sweep. After `reset` or
    `deactivated` it is a device that has not been told yet, logged at `info` (every device of the
    user hits it). After `logout`, `signout_all` or `password_change` — what a user does to cut
    off a thief — it is logged at `warn` as "refresh token replayed after the session was ended",
    apart from reuse (review of #125). `rotated`, `superseded`, `reuse` and any reason this build
    cannot read keep the reuse `warn` and the sweep.
  - **The protected methods assume this issuer is the only verifier.** They read the
    principal's subject as a local user id, which holds because one service runs one mode (see
    "Coexistence with OIDC"). A product that composes a second verifier into this service must
    tag local principals or check the issuer first: a foreign subject that parsed as a local id
    could otherwise sign that user out everywhere.
- **Password reset, as built in slice 4b** (amended 2026-11-21, RT-64):
  - **Forgot queues an unconditional request row, and the sender resolves the account.** This
    replaces "queues a token only if the account exists". `RequestPasswordReset` (public)
    writes one `outbound_email` row (`reset_password`, payload `{}`) for every syntactically valid
    address and never reads `users`. A read-then-conditional-write would commit a write for an
    existing account and a read-only transaction for an unknown one, and only the first pays a
    WAL flush at commit, which sampled timing can see when no argon2 drowns it. With one
    unconditional `INSERT`, the work is identical for an unknown, unverified, deactivated and
    normal address by construction, not by calibration. Both its budgets (`reset_request_ip`,
    `reset_request_email`) are checked in memory first, on the address as typed, so its 429 is
    account-independent too.
  - **Residual risk: the sender's timing.** "Identical by construction" holds for the request,
    not for the system. A row for an account costs the sender a mint and an SMTP exchange; a row
    for no account costs nothing, since it is deleted before the claim. Rows are sent one at a
    time in queue order. So an attacker who queues a target's address ahead of a mail to
    themselves (behind enough rows of their own accounts to push it into the next pass) can tell
    from when their own mail arrives whether the target has an account (security review of #129,
    LOW-2). It is **cheap, not slow**: with 19 accounts of their own kept at the cap (which costs
    57 mails an hour to the attacker's own mailboxes), the signal is one whole SMTP exchange per
    pass, and relay jitter does not hide it (the security recheck separated every state in 6 of 6
    rounds). The first "yes" mails the target a reset link. **The target's cap does not stop
    it**: a capped target still takes a batch slot and a lock-and-count round trip, so an
    attacker who has already sent the target its three links can keep probing without mailing it
    again, with a weaker signal that depends on the replica's load (security recheck of #129,
    INFO-3). Claiming reset mail separately does not close it, because the attacker's own reset
    can be the probe; only sends that do not wait on each other would. Accepted; revisit if a
    product must keep registration status secret from an attacker willing to hold 19 accounts.
  - **The sender** resolves the address to an account that is not deactivated. An unknown or a
    deactivated address gets **no mail**, and its row is deleted: mailing an address with no
    account would make the service a mail cannon, and telling a deactivated account's owner is
    product policy. An unverified account does get a link: reset is how its owner reclaims it.
    Under the account's row lock, the sender counts the account's reset links minted in the last
    hour (`one_time_tokens` rows, by UUIDv7 `id`, so the primary key serves the range) and sends
    nothing at `reset_mail` (3). Exhaustion is silent. The cap is **a count in the database, not
    a limiter bucket**. An in-memory table keyed by account can be filled with accounts an
    attacker registers (unverified is enough). Every account past it then shares one overflow
    bucket, which the attacker can aim at a victim, ten times the cap, and then drain so that
    nobody else's reset is sent (security review of #129, MEDIUM-1). A count has no table to
    fill, and it holds across replicas. **The window trusts replica clocks:** an id carries the
    minting replica's clock and the window the counting replica's, so a skew of S shortens or
    lengthens the window by S (at S ≥ 1 h a lagging replica's links are never counted by the
    others, and gross lead blocks an account's links for hours). It assumes synced (NTP) clocks
    (security recheck of #129, INFO-2). A send that the transport knows left the relay without the
    message deletes its link, so a retry is not counted twice: a connection, TLS or AUTH failure,
    or a **4xx or 5xx reply** at any command or to the message itself (RFC 5321: the relay did not
    take it). So a **throttling or greylisting relay** ("421/450/451, try again later") costs an
    account no links: the row retries on its backoff, and only the link finally delivered counts.
    **Any other failure spends the link and keeps it counted** (RT-96, security recheck of #129,
    R1-LOW-1): a relay that took the message and then gave no reply (it timed out, hung up, or sent
    an incomplete reply) may still deliver it, and deleting its link made every such retry an
    uncounted mail. During that fault an account's three links an hour can go to retries of one
    request: the fourth attempt finds the cap spent and the request is dropped, and the owner's
    next request in that hour is capped too. That errs toward less mail. A relay that refuses
    with a reply and delivers anyway breaks RFC 5321, and its mails are not counted. Rows for an
    address with no live account are deleted set-wise before each claim, so a flood of made-up
    addresses takes no batch slot and real mail does not queue behind it. Then it mints the link
    (`reset_token_ttl_seconds`, below) and sends. **Older links are spent only after a successful
    send**, those with an `id` below the new one's: spending them at mint would let a failed send
    kill the link the user holds, and `id <` (not `<>`) keeps two replicas delivering at once from
    spending each other's links.
  - **`ResetPassword`** (public) checks the sizes, the password policy and the network budget,
    reads the link (no password work for a dead one, so the endpoint buys no unauthenticated
    argon2), charges `reset_email` on the link's address, hashes, and then, in one transaction
    under the user's lock: spends the link (unused, unexpired, `reset_password`, and still the
    account's address), sets the password identity's credential (creating it for a Google-only
    account), marks the address verified, revokes every family (`reset`), spends every other
    unused one-time token of any purpose, and queues the `password_changed` notice. Every refusal
    is the same `unauthenticated` "the link is invalid, used or expired; request a new one".
  - **A reset returns no session.** The caller signs in with the new password through `Login`:
    one path from a password to a session, behind the login budgets, and no shortcut around a
    later second factor. If auto sign-in is ever wanted, the change returns a fresh family minted
    in the reset's transaction, as `ChangePassword` does. A reset does **not** refill the login
    failure budgets: `Bucket` has no safe per-key reset while reservations are pinned.
  - **A reset on an unverified account removes every non-password identity** — the Google rule
    above, in reverse. Marking the address verified is safe only if nothing the earlier, unproven
    registrant set up survives: the password is replaced, the sessions revoked, and any other
    identity (a Google one linked by a non-authoritative token) deleted. A verified account's
    identities were linked by its verified owner and stay.
  - **`[auth] reset_token_ttl_seconds`**, default 1800, accepted 300..=3600 and counted from
    when the sender mints the link. Flat in `[auth]` beside the other lifetimes, not an
    `[auth.reset]` table that would hold one key. The upper bound has the access TTL's reason: a
    value meant as minutes and written as seconds would turn a 30-minute link into a 21-day one.
    Verification links stay a fixed 24 hours.
  - **No schema change.** `purpose`, `template` and `revoked_reason` are free text, and the
    identity upsert's conflict target is the existing `identities_one_per_provider`.
- **The web, signed in, as built in slice 3b** (amended 2026-11-22, RT-64; design
  `rt64-web/design.md`, every §14 recommendation approved):
  - **The routes.** `cargo xtask add-auth-accounts <service> --web` writes them into
    `src/auth/web.rs`, merged in `build_router` beside the JWKS (so inside the RPC layer and the
    timeout, before the SPA fallback), with a 16 KiB body limit:

    | Route | Calls | Answer |
    |---|---|---|
    | `GET /auth/login` | — | the sign-in and registration page, with fixed notices (`?registered=1`, `?reset=1`, `?ended=1`) |
    | `POST /auth/password/login` | `Auth::login` | 303 `/` with the cookie; 401 page, the same for every refusal |
    | `POST /auth/password/register` | `Auth::register` | 303 `/auth/login?registered=1` whatever the address's state; with verification off, 303 `/` with the cookie, and 409 for a taken address |
    | `GET /auth/verify-email?token=` | — (syntax only) | the password form, the token in a hidden input; an "invalid link" page that does not echo a malformed token |
    | `POST /auth/verify-email` | `Auth::verify_email` | 303 `/` with the cookie; 401 page that keeps the token |
    | `POST /auth/session` | `Auth::refresh` | 0029's `{access_token, expires_in, name}` and the rotated cookie; 401 and the cookie cleared for a missing, unopenable or refused cookie; 429 and 500 keep it |
    | `POST /auth/logout` | `Auth::logout` | `{"end_session_endpoint":null}`, the cookie cleared |
    | `GET /auth/assets/{auth.css,strip-token.js}` | — | static, `public, max-age=3600` |

    Each is a thin layer over the method the RPC calls, on the same limiter, so a budget spent
    through one is spent for the other; the layer never calls the limiter and reads the store
    only for `name` (`SqlStore::display_name`: the display name, or the address). The pages are
    templates the product restyles, worded through `crates/i18n` (`auth.*`, en and hr; a locale
    the product has beyond those gets an English copy marked untranslated) in the language
    `Accept-Language` picks. There is no `next` parameter: every success goes to a fixed path.
  - **The cookie** is 0029's `__Host-session`, built by the same `oidc::bff` functions, sealing
    this issuer's opaque refresh token. A leaked `cookie_key` alone forges nothing: sealing a
    cookie needs a live refresh token, and those exist only hashed at rest.
  - **A sign-in over another session's cookie revokes that session's family**, after the new one
    is inserted and best effort (a failure is logged, the new session stands): otherwise every
    account switch would leave a live 30-day family behind, reachable by any copy of the old
    cookie. This covers login, verification and registration with verification off.
  - **Logout always clears the cookie**, even when the store fails (500): the user asked to be
    signed out, and the SPA drops its token whatever the status. The family left live then
    matters only to a copy of the cookie, and the 500 and the `error` log say so.
  - **`cookie_key`** is a field of `[auth]` in every build of `crates/accounts`. An issuer without
    the pages refuses it by name (`AuthSettings::validate`); a web issuer requires it by name
    (`validate_web`, which also holds `public_url` to 0029's browser-origin rule), and its
    `Accounts` keeps the key and the origin for the routes. The `web` feature on the service's
    `accounts` dependency is the one signal that an issuer serves the web: the generator reads it,
    and nix discovery's `hasWebAuth` does, so the VM tests supply the public test cookie key.
  - **No `/auth/logout-everywhere`.** The SPA calls `SignOutEverywhere` with its bearer token,
    then `POST /auth/logout` to drop the dead cookie: one route fewer, the same `UPDATE`.
  - **`oidc::bff` reads every `Cookie` header field** (HTTP/2 may split them, RFC 9113 §8.2.3),
    first in field order winning: the one behaviour change for an OIDC `--web` service.
  - **Headers.** Every page sends `Content-Security-Policy: default-src 'none'; style-src 'self';
    script-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri
    'none'`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options:
    nosniff`, `X-Frame-Options: DENY`, `Cross-Origin-Opener-Policy: same-origin`, and
    `Content-Language` with `Vary: Accept-Language`; the JSON routes send `no-store` and
    `nosniff`. The policy is a per-page value so slice 7 can add Google's origins to the sign-in
    page only: the link pages keep this exact policy, which no third party can widen.
  - **CSRF and links.** Every POST passes 0029's rule (`Sec-Fetch-Site: same-origin`, else an
    `Origin` equal to `public_url`'s, else 403), with no token. No GET reads or writes anything,
    so a mail scanner that follows a link spends nothing; the link page posts the token in its
    body and strips it from the address bar (`strip-token.js`, same-origin, cosmetic).
  - **A stale tab's 401 may clear a cookie a sign-in just set** (design W18): it needs a refresh
    in flight during the submit, and fails safe (signed out). Accepted, to keep 0029's "401
    clears the cookie".
  - **Upgrade note.** A deployment sets `APP__AUTH__COOKIE_KEY_FILE` (`openssl rand -base64 32`)
    before deploying the pages, or the service refuses to start, naming `auth.cookie_key`.
    `APP__AUTH__PUBLIC_URL` must be the origin browsers use. A web shell links `/auth/login` and,
    in development, proxies `/auth` to the service. Proxy access logs should drop query strings
    under `/auth/`. Slice 3c added the reset and change pages (below), so every link a mail
    carries now lands on a page of this issuer.
- **Reset and change on the web, as built in slice 3c** (amended 2026-11-23, RT-64; the same
  design):
  - **The routes**, in the same `src/auth/web.rs`, under the same CSRF rule, body limit and page
    headers:

    | Route | Calls | Answer |
    |---|---|---|
    | `GET /auth/password/forgot` | — | the address form; `?sent=1` adds the fixed "if an account exists for that address, we sent it a link" notice, with the link's lifetime |
    | `POST /auth/password/forgot` | `Auth::request_reset` | 303 `/auth/password/forgot?sent=1` for every address the core accepts; 400 and 429 only for the input and the budgets 4b keys by network and address |
    | `GET /auth/password/reset?token=` | — (syntax only) | the new password twice, the token in a hidden input; the "invalid link" page, offering a new link and not echoing the token, for one that could not be a link's |
    | `POST /auth/password/reset` | `Auth::complete_reset` | 303 `/auth/login?reset=1`, **no cookie** (a reset starts no session); 400 (policy, or the two passwords differ) and 429 keep the token, unspent; 401 "invalid link" page for every dead link |
    | `GET /auth/password/change` | — | the current password, and the new one twice |
    | `POST /auth/password/change` | `SqlStore::session_owner`, then `Auth::change_password` | 303 `/?changed=1` with the **fresh family's** cookie; 401 without a live session; 403 wrong password; 409 no password; 400; 429 |

    The forgot answer is the same for an unknown, unverified, deactivated or normal address: the
    core writes the same outbox row for each and the sender decides who gets mail (slice 4b), and
    the page carries no address. The reset and change forms compare their two new passwords
    themselves, before calling the core: a comparison with no account or link in it, which does
    no work and so spends no budget.
  - **The change's session is the cookie's.** The RPC reads the signed-in user from the access
    token; the page has none, so `SqlStore::session_owner` reads the user of the cookie's refresh
    token, if that token is unrevoked and unexpired and its user is not deactivated: `SELECT
    user_id FROM refresh_tokens t JOIN users u … WHERE t.token_hash = $1 AND t.revoked_at IS NULL
    AND t.expires_at > $now AND u.deactivated_at IS NULL`. It is a read outside the `Store` trait
    (not part of the refresh protocol), it spends, rotates and extends nothing, and a token past
    its rotation is no one's session here, even inside the grace window. Without a live session
    the answer is 401 and nothing else runs; the cookie is left alone, because it may be one a tab
    has just rotated and `/auth/session` is the route that ends a session in the browser.
  - **The rest is the RPC's.** `Auth::change_password` checks the current password against the
    login failure pair the sign-in form shares, ends every family (this browser's too) and starts
    a fresh one in the same transaction; the page sets that family's cookie and drops the access
    token the core mints for the RPC's body. Every other browser is signed out at its next
    `/auth/session`. A change racing `SignOutEverywhere` is decided by the user's row lock, as for
    the RPC: a change that reaches it after the sign-out keeps its fresh family, one before it
    loses that family too, and the new password stands either way. The page checks the cookie
    before the lock, as the RPC checks its access token before it; the RPC's token stays good for
    its whole lifetime, so the page is the stricter of the two.
  - **Who is signed in when a reset link is followed** stays design Q10's: a reset sets and
    clears no cookie; the core's revocation ends this browser's session if it was the same
    user's, and leaves another user's alone.
  - **The token pages keep one policy.** The reset page loads only `auth.css` and
    `strip-token.js`, sends the exact CSP above, `no-store` and `no-referrer`, posts the token in
    its body from a form whose action has no query, and writes the token back only when it has a
    link token's shape. A refused POST keeps it only when the link may still work.
- **Password policy.** At least 8 characters and at most 128, with no composition rules (NIST SP
  800-63B's shape). Checking against breached-password lists is deferred. argon2id parameters at
  or above OWASP's minimum: m = 19 MiB, t = 2, p = 1.

### Coexistence with OIDC

**v1: one service runs one mode.** `add-auth-accounts` refuses a service that has run
`add-auth-oidc`, and the reverse, and each names the other in the message. A product can still
have both kinds of service. But no single service accepts both its own tokens and an outside
IdP's, because `Principal.subject` would then mean two different things, in two namespaces, to the
same handler. RT-62's roles need one meaning.

**When the two meet, enterprise SSO joins our accounts as an upstream identity provider, like
Google, not as a second issuer** (decided 2026-11-14). A user signs in through Pocket ID or
Keycloak via the 0029 authorization-code machinery. The callback verifies the IdP's ID token,
resolves an `identities(provider = 'oidc:<issuer>', subject = sub)` row, and starts *our* session.
Handlers keep one subject namespace, RT-62's roles attach to our users, and 0029's callback code
is reused. Building it is a follow-up with its own record. v1 builds only the room for it: the
`provider` column is free text.

### How it ships

- **The generator: `cargo xtask add-auth-accounts <service> [--web] [--google]`.**
  - **It requires** `add-database` on the service, and refuses `add-auth-oidc`.
  - **It writes:**
    - `crates/accounts`, once, from embedded sources, with a parity test, as for `crates/oidc`;
    - `crates/oidc`, if absent, because the verifier and the key cache are its own;
    - the migrations, entities and store;
    - the `[auth]` settings and their `validate()`;
    - the verifier wiring in place of `NoIdentities`;
    - the `AuthService` handlers, and the `PUBLIC` list entries;
    - with `--web`, the BFF routes and the sign-in page;
    - with `--google`, `[auth.google]` and its routes and RPC.
  - **It appends its recipe entry** ([ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)) after a successful run, and generates no secrets,
    so replay is deterministic.
  - **It emits an upgrade note** naming the settings a deployment must set before the first
    deploy (`docs/upgrading.md`, [ADR 0030](https://forge.ugalabugala.org/manjo/rust-app-template/src/commit/dac18c56345f47c0413a8784080100323e63c289/docs/adr/0030-products-update-by-regenerating-and-merging.md)): `public_url`, `cookie_key` and `signing_key`, plus
    the Google client IDs with `--google`.
- **The proto.** `auth.v1.AuthService` is written into the service's proto by the generator
  through the existing `new-rpc` machinery, and generated code is committed (ADR 0004).
- **`cli new`.** No new flag in v1. The generator is the opt-in, as for OIDC, and the recipe
  records it. `cli new --auth accounts` would only be a recipe step run early, and can come
  later.
- **The example app.** The counter's web shell works unchanged against a converted `services/api`.
  **Native password login, and Google on desktop and Android, are a follow-up phase**
  (decided 2026-11-14). v1 is the service, the web, password, Google on the web, and the gaps
  above.
  `AuthService` ships in v1, so the follow-up is client work only. It changes
  `apps/counter/client`'s `login` feature, which today speaks only OIDC (0028), and it starts by
  verifying the Android `aud` fact noted above.
- **Configuration**, all validated at load, before sockets open:
  - `[auth] public_url`, `cookie_key` as in 0029;
  - `audience`;
  - `[auth.issuer] signing_key` and `published_keys`;
  - the three lifetimes;
  - `require_email_verification`;
  - `[auth.email]` (transport and from-address);
  - `[auth.rate_limit]`;
  - `[auth.google]`.
- **Tests and gates.**
  - **Unit, in `crates/accounts`:**
    - the family state machine: rotation, the lost-race path, the grace window, a reuse sweep,
      a swept family never revived, and a forked lineage superseded after the window;
    - a sign-then-verify round trip through `oidc::Verifier::local`;
    - Google token checks against an in-test JWKS built from `oidc::testing`'s test-only keys:
      each `aud`, both `iss` spellings, expiry, nonce, the `hd`/gmail authority rule, and every
      linking branch;
    - `Cache-Control` handling;
    - settings validation.
  - **Integration, in the service, against Postgres** (the `add-database` harness): register,
    verify, login, refresh, reuse, logout, sign out everywhere, forgot and reset, rate limiting,
    and deactivation at refresh, all through the real router and the real `LogMailer` outbox.
  - **`just check-template`** gains probes for `add-database` + `add-auth-accounts` and
    `--web --google`, compiled with clippy `-D warnings`.
  - **`cargo deny`** covers the new dependencies (`argon2`, `governor`, and the mail transport).
  - **The pipeline VM tests** supply a public test-only signing key and cookie key, as 0029 did.
- **Keycloak in CI (RT-62) is not needed by this record.** The issuer is tested in-process, and
  Google is replaced by a local JWKS, because it can't run in CI. It becomes relevant to the
  upstream-OIDC follow-up, which would need a real IdP to sign in through. And
  RT-62 depends on this record, not the other way round: roles need the `users` table this
  record creates.

## Consequences

- **A product can have accounts without running an IdP.** The template still ships none: the
  seam (ADR 0012) and `NoIdentities` are unchanged, and the generator is the opt-in, as in 0027.
- **`crates/oidc` grows three small pieces:**
  - a local key source;
  - an optional `jwks_uri`;
  - `Cache-Control` handling.

  Its `bff` cookie and CSRF helpers also become public. It still verifies, and never signs.
  Signing lives in `crates/accounts`, so the "this crate never mints a token" property moves
  with the code rather than disappearing.
- **The issuing service becomes stateful in a way 0029's BFF was not.** Every `/auth/session`
  is a database write, so a Postgres outage signs no one in and refreshes no one. Requests with
  an unexpired access token keep working, since verification is local.
- **0029's multi-tab risk is closed** for this mode, for tabs that share the cookie jar, by the
  grace window, and the SPA keeps its Web Locks anyway. Two holders that each keep their own token
  of one session are not covered: the supersede rule signs both out at the first refresh after the
  window (the cost of catching a token replayed inside it).
- **The fishing port is a rewrite against sea-orm 1.1 and a store trait**, carrying three fixes:
  - atomic rotation;
  - a deactivation check at refresh;
  - no refresh token in a web response body.

  fishing keeps its defects until someone ports the fixes back. That's not tracked here.
- **This record is inherited by products** (`INHERITED_ADRS`), like 0027–0029. The decision lives
  in the product's `services/` and `crates/`.

## What was rejected, and why

- **HS256, as fishing does it.** The existing verifier refuses HMAC by design. A shared secret
  would give every verifying service the power to mint. And the JWKS rotation path already
  exists for key pairs.
- **Issuing tokens through an embedded or bundled IdP** (Keycloak or Pocket ID in the product's
  deployment). That's the 0027–0029 option. For a consumer product it moves the user database
  into software the product doesn't own, and it still needs custom work for Google linking
  rules and mail.
- **A multi-issuer verifier for enterprise SSO beside local accounts.** It would dispatch on
  `iss` and accept both the IdP's tokens and ours. Handlers would then get subjects from two
  namespaces, and RT-62's roles would need a user record that one of them doesn't have. The
  upstream identity keeps one namespace.
- **Users keyed by email.** Google says never to. Emails change, are recycled, and are only
  sometimes Google's to vouch for. `sub` is the key, and email is an attribute.
- **Verifying Google tokens on every API request.** It would make Google's `sub` our principal,
  tie every request to Google's key availability, and give password users and Google users two
  kinds of subject. Google's ID token is exchanged once, for ours.
- **GIS redirect mode with `g_csrf_token`.** It works, but it needs a cross-site POST that the
  0029 CSRF rule rightly refuses, and an exemption with its own double-submit check. The nonce in
  the existing flow cookie keeps one rule for every POST.
- **A minimal `/.well-known/openid-configuration`, so other services need no verifier change.**
  It would advertise an OpenID provider we are not. An optional `jwks_uri` is one field.
- **Sending mail inline from handlers.** Mail latency and outages would become sign-in latency
  and outages, and the timing of "forgot password" would reveal whether an account exists. The
  outbox costs one table.
- **Persistent account lockout after N failures.** Rejected. The chosen failed-login buckets
  refill automatically, but distributed guessing can temporarily exhaust the hourly
  backstop and deny the owner, as explicitly accepted in the rate-limit amendment.
- **Leaving fishing's body-and-cookie refresh token as it is.** On the web, that puts the
  long-lived credential where page script can read it, which is what 0029's whole design exists
  to prevent.
