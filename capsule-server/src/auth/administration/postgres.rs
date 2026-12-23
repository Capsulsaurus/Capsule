//! [`PostgresAccountLinks`] — the provider links on the `accounts` rows.
//!
//! Over the connection alone, so a maintenance command needs neither the password verifier nor
//! the account key the serving adapters are built with.

use jiff::Timestamp;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, QueryResult, Statement, Value};

use super::{AccountEntry, AccountLinks, AccountSelector, IssuerRewrite, ProviderIdentity};
use crate::auth::directory::{DirectoryError, DirectoryFuture};
use crate::postgres::error::Port;
use crate::postgres::time::to_micros;
use crate::store::{StoreError, UserId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "account links",
    record: "Account",
};

/// The durable [`AccountLinks`].
#[derive(Debug, Clone)]
pub struct PostgresAccountLinks {
    connection: DatabaseConnection,
}

impl PostgresAccountLinks {
    /// The links of the accounts in `connection`'s database.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }

    async fn rows(
        &self,
        sql: &str,
        values: impl IntoIterator<Item = Value>,
        doing: &'static str,
    ) -> Result<Vec<QueryResult>, DirectoryError> {
        self.connection
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                sql,
                values,
            ))
            .await
            .map_err(PORT.failing(doing))
            .map_err(unavailable)
    }

    async fn plan(&self, from: &str, to: &str) -> Result<IssuerRewrite, DirectoryError> {
        let rows = self
            .rows(
                "SELECT a.user_id, EXISTS ( \
                   SELECT 1 FROM accounts b \
                   WHERE b.oidc_issuer = $2 AND b.oidc_subject = a.oidc_subject \
                     AND b.user_id <> a.user_id \
                 ) AS held \
                 FROM accounts a WHERE a.oidc_issuer = $1 ORDER BY a.user_id COLLATE \"C\"",
                [Value::from(from.to_owned()), Value::from(to.to_owned())],
                "planning an issuer rewrite",
            )
            .await?;
        let mut plan = IssuerRewrite::default();
        for row in &rows {
            let user = user_from(row)?;
            if field::<bool>(row, "held")? {
                plan.collisions.push(user.clone());
            }
            plan.accounts.push(user);
        }
        Ok(plan)
    }
}

/// A store fault is a directory fault, as it is for the account store.
fn unavailable(error: StoreError) -> DirectoryError {
    DirectoryError::Unavailable {
        detail: error.to_string(),
    }
}

/// One column of `row`.
fn field<T: sea_orm::TryGetable>(row: &QueryResult, name: &str) -> Result<T, DirectoryError> {
    row.try_get("", name)
        .map_err(PORT.failing("reading an account's link"))
        .map_err(unavailable)
}

fn user_from(row: &QueryResult) -> Result<UserId, DirectoryError> {
    field::<String>(row, "user_id").map(UserId::new)
}

impl AccountLinks for PostgresAccountLinks {
    fn find<'a>(
        &'a self,
        selector: &'a AccountSelector,
    ) -> DirectoryFuture<'a, Option<AccountEntry>> {
        Box::pin(async move {
            let (column, key) = match selector {
                AccountSelector::User(user) => ("user_id", user.as_str()),
                AccountSelector::Email(email) => ("email", email.as_str()),
            };
            let rows = self
                .rows(
                    &format!(
                        "SELECT user_id, oidc_issuer, oidc_subject FROM accounts \
                         WHERE {column} = $1"
                    ),
                    [Value::from(key.to_owned())],
                    "finding an account",
                )
                .await?;
            let Some(row) = rows.first() else {
                return Ok(None);
            };
            let issuer: Option<String> = field(row, "oidc_issuer")?;
            let subject: Option<String> = field(row, "oidc_subject")?;
            Ok(Some(AccountEntry {
                user_id: user_from(row)?,
                identity: issuer
                    .zip(subject)
                    .map(|(issuer, subject)| ProviderIdentity { issuer, subject }),
            }))
        })
    }

    fn holder<'a>(&'a self, identity: &'a ProviderIdentity) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            self.rows(
                "SELECT user_id FROM accounts WHERE oidc_issuer = $1 AND oidc_subject = $2",
                [
                    Value::from(identity.issuer.clone()),
                    Value::from(identity.subject.clone()),
                ],
                "finding an identity's account",
            )
            .await?
            .first()
            .map(user_from)
            .transpose()
        })
    }

    fn link<'a>(
        &'a self,
        user: &'a UserId,
        identity: &'a ProviderIdentity,
        at: Timestamp,
    ) -> DirectoryFuture<'a, bool> {
        Box::pin(async move {
            // The guard answers the ordinary collision. One that commits between the guard and
            // the write meets the unique index, and the statement fails with nothing written.
            let rows = self
                .rows(
                    "UPDATE accounts SET oidc_issuer = $2, oidc_subject = $3, updated_at = $4 \
                     WHERE user_id = $1 AND NOT EXISTS ( \
                       SELECT 1 FROM accounts b \
                       WHERE b.oidc_issuer = $2 AND b.oidc_subject = $3 AND b.user_id <> $1 \
                     ) RETURNING user_id",
                    [
                        Value::from(user.as_str().to_owned()),
                        Value::from(identity.issuer.clone()),
                        Value::from(identity.subject.clone()),
                        Value::from(to_micros(at)),
                    ],
                    "linking an account",
                )
                .await?;
            Ok(!rows.is_empty())
        })
    }

    fn plan_rewrite<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> DirectoryFuture<'a, IssuerRewrite> {
        Box::pin(self.plan(from, to))
    }

    fn rewrite_issuer<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        at: Timestamp,
    ) -> DirectoryFuture<'a, IssuerRewrite> {
        Box::pin(async move {
            let plan = self.plan(from, to).await?;
            if !plan.collisions.is_empty() || plan.accounts.is_empty() {
                return Ok(plan);
            }
            // One statement, so a collision that appears after the plan fails the whole move on
            // the unique index rather than leaving half the accounts at each issuer.
            let mut accounts = self
                .rows(
                    "UPDATE accounts SET oidc_issuer = $2, updated_at = $3 \
                     WHERE oidc_issuer = $1 RETURNING user_id",
                    [
                        Value::from(from.to_owned()),
                        Value::from(to.to_owned()),
                        Value::from(to_micros(at)),
                    ],
                    "rewriting an issuer",
                )
                .await?
                .iter()
                .map(user_from)
                .collect::<Result<Vec<_>, _>>()?;
            accounts.sort();
            Ok(IssuerRewrite {
                accounts,
                collisions: Vec::new(),
            })
        })
    }
}
