//! The columns the sign-in rules need: which sign-in a session descends from, which session its
//! refresh closed, and which session an identity-provider ceremony re-authenticates. The account lockout's columns go: no account is
//! ever locked (ADR-0024).
//!
//! A session open when this runs becomes a lineage of its own, named by its session id: nothing
//! recorded which sign-in it came from, and one row is the whole of what is known about it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const UP: &str = r"
ALTER TABLE auth_sessions ADD COLUMN lineage TEXT, ADD COLUMN rotated_from TEXT;
UPDATE auth_sessions SET lineage = session_id;
ALTER TABLE auth_sessions ALTER COLUMN lineage SET NOT NULL;
CREATE INDEX idx_auth_sessions_lineage ON auth_sessions (lineage);

ALTER TABLE oidc_authorizations ADD COLUMN reauthenticates TEXT;

ALTER TABLE accounts DROP COLUMN failures, DROP COLUMN last_failure_at;
";

const DOWN: &str = r"
ALTER TABLE accounts
    ADD COLUMN failures BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN last_failure_at BIGINT;

ALTER TABLE oidc_authorizations DROP COLUMN reauthenticates;

DROP INDEX idx_auth_sessions_lineage;
ALTER TABLE auth_sessions DROP COLUMN rotated_from, DROP COLUMN lineage;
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
