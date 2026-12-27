//! The accounts schema (`docs/adr/0031`), written by `cargo xtask add-auth-accounts`.
//!
//! Plain SQL keeps the credential CHECK and partial live-token indexes explicit (owner decision
//! 2026-11-15). Rust owns address canonicalisation; the unique email column uses byte equality,
//! not a locale-dependent database `lower()` or nondeterministic collation.
//!
//! Ids are UUIDs minted by the service (v7), never serials: `users.id` is a token's `sub`, and a
//! serial would tell anyone holding one how many accounts exist.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = r#"
CREATE TABLE users (
    id                 uuid PRIMARY KEY,
    email              text COLLATE "C" NOT NULL,
    email_verified_at  timestamptz,
    display_name       text NOT NULL DEFAULT '',
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz,
    deactivated_at     timestamptz
);
CREATE UNIQUE INDEX users_email_key ON users (email);

CREATE TABLE identities (
    id             uuid PRIMARY KEY,
    user_id        uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    provider       text NOT NULL,
    subject        text NOT NULL,
    credential     text,
    email_at_link  text,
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
    token_hash      bytea NOT NULL UNIQUE,
    created_at      timestamptz NOT NULL DEFAULT now(),
    expires_at      timestamptz NOT NULL,
    revoked_at      timestamptz,
    revoked_reason  text
);
CREATE INDEX refresh_tokens_family ON refresh_tokens (family_id) WHERE revoked_at IS NULL;
CREATE INDEX refresh_tokens_user   ON refresh_tokens (user_id)   WHERE revoked_at IS NULL;
-- The sweeper's range (`auth/sweeper.rs`, RT-125): dead rows by expiry, so a pass reads them and not
-- the table, which gains a row per refresh. The live-family check it makes per row is served by
-- `refresh_tokens_family` above. Deliberately no `one_time_tokens (user_id)`: the sweeper never looks
-- a row up by user; what does is rare (a reset, a password change, a deactivation) or one scan per
-- delivered reset mail (the sender's supersede) and per registration replacement, over a table the
-- sweeper keeps to about `retention` of links (a scan of 200 000 rows: 56 ms). Add it when a
-- measurement says that matters.
CREATE INDEX refresh_tokens_expires ON refresh_tokens (expires_at);

CREATE TABLE one_time_tokens (
    id          uuid PRIMARY KEY,
    user_id     uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    purpose     text NOT NULL,
    token_hash  bytea NOT NULL UNIQUE,
    email       text NOT NULL,
    expires_at  timestamptz NOT NULL,
    used_at     timestamptz
);

CREATE TABLE outbound_email (
    id          uuid PRIMARY KEY,
    recipient   text NOT NULL,
    template    text NOT NULL,
    payload     jsonb NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    sent_at     timestamptz,
    attempts    integer NOT NULL DEFAULT 0,
    last_error  text,
    -- A sender's lease on this row, in its own committed transaction before SMTP starts. Another
    -- replica may retry the row once it expires; a sender that dies leaves its rows to be
    -- retried, and one that lives does not hold locks across the network.
    claimed_until timestamptz
);
CREATE INDEX outbound_email_unsent ON outbound_email (created_at) WHERE sent_at IS NULL;
"#;

const DOWN: &str = r"
DROP TABLE outbound_email;
DROP TABLE one_time_tokens;
DROP TABLE refresh_tokens;
DROP TABLE identities;
DROP TABLE users;
";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}
