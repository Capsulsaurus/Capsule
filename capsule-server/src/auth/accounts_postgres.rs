//! [`PostgresAccounts`] — the durable account store (#402).
//!
//! # Four ports, one table, one adapter
//!
//! [`AccountRegistry`], [`AccountDirectory`], [`AccountProfiles`] and [`PasswordChange`] are four
//! ports because they answer four questions with four disclosure contracts — registration has to
//! say whether an address is taken, authentication must not — and their module docs argue that at
//! length. None of that makes them four *stores*: one row holds every fact all four read, and
//! splitting it across four tables would buy nothing.
//!
//! [`FederatedAccounts`] is the fifth port on the same row (#460). An account an OpenID Connect
//! sign-in created is a row with a **null credential**, the provider's verified address if it
//! asserted one, and the `(oidc_issuer, oidc_subject)` link — so the `409` for an address a
//! password account holds is the address index's answer, the profile is the same row's, and no
//! credential presentation can reach a password that does not exist: every statement that
//! verifies or replaces a credential is filtered on `credential IS NOT NULL`.
//!
//! # Nothing is held while a hash runs
//!
//! Argon2id runs outside every statement, and off the async runtime. It costs tens of
//! milliseconds, and a verification held inside a transaction is a row lock held for the length
//! of the slowest primitive in the process.
//!
//! # Addresses are compared verbatim
//!
//! `email` carries a plain unique index and no `lower()`, no `citext`, no folded companion
//! column. Case folding is a normalization policy no port describes, and the conformance suite
//! asserts the consequence — `addresses_are_compared_verbatim` — precisely because a `citext`
//! column is the kind of thing that changes an identity decision without anybody making one.

use std::sync::Arc;

use jiff::Timestamp;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, Value};

use super::credential::{CredentialError, Credentials};
use super::directory::{AccountDirectory, Authentication, DirectoryError, DirectoryFuture};
use super::oidc::{FederatedAccounts, FederatedLink, VerifiedIdentity, reserved_address};
use super::profile::{
    AccountProfiles, PasswordChange, PasswordChanged, ProfileRecord, ProfileUpdate,
};
use super::registry::{AccountRegistry, Registration};
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, to_micros};
use crate::store::{Clock, StoreError, UserId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "accounts",
    record: "Account",
};

/// The durable account store.
#[derive(Clone)]
pub struct PostgresAccounts {
    connection: DatabaseConnection,
    credentials: Credentials,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for PostgresAccounts {
    /// Names the type and never the state, for the reason [`Credentials`] does: the state is a
    /// pool holding a URL with a password in it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresAccounts").finish_non_exhaustive()
    }
}

impl PostgresAccounts {
    /// An account store over `connection`.
    ///
    /// The verifier is passed in rather than constructed here because building one costs an
    /// Argon2id hash (the timing-equalized miss's decoy), and a composition root that builds
    /// several adapters should pay that once.
    pub fn new(
        connection: DatabaseConnection,
        credentials: Credentials,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            connection,
            credentials,
            clock,
        }
    }

    /// Read the account `column` = `key` names and verify `password` against it.
    ///
    /// The shared body of the two [`AccountDirectory`] methods: they differ only in how they find
    /// the account, and that is exactly the difference the port wants them to have. `column` is a
    /// `&'static str` chosen from two literals below and never from a caller.
    ///
    /// A row whose credential is null, a federated account, is answered as no account at all: there
    /// is nothing to verify (#460).
    async fn decide(
        &self,
        column: &'static str,
        key: &str,
        password: &str,
    ) -> Result<Authentication, DirectoryError> {
        let found = self
            .connection
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!(
                    "SELECT user_id, credential FROM accounts \
                     WHERE {column} = $1 AND credential IS NOT NULL"
                ),
                [Value::from(key.to_owned())],
            ))
            .await
            .map_err(PORT.failing("looking an account up"))
            .map_err(store_unavailable)?;
        let Some(row) = found else {
            // The timing-equalized miss. Refusing here without doing the work would leak the
            // difference between an unknown address and a wrong password in the response time,
            // whatever the body said.
            self.credentials
                .absorb_miss(password)
                .await
                .map_err(unavailable)?;
            return Ok(Authentication::Refused(None));
        };
        let read = |name: &str| {
            row.try_get::<String>("", name)
                .map_err(PORT.failing("reading an account row"))
                .map_err(store_unavailable)
        };
        let user_id = UserId::new(read("user_id")?);
        let granted = self
            .credentials
            .verify(password, &read("credential")?)
            .await
            .map_err(unavailable)?;
        Ok(if granted {
            Authentication::Granted(user_id)
        } else {
            Authentication::Refused(Some(user_id))
        })
    }

    /// The profile of `user`, read through whatever connection the caller has.
    ///
    /// Every row has one: a federated account whose provider asserted no verified address reads
    /// back with [`ProfileRecord::email`] `None` (the OIDC accounts module docs), and the
    /// in-memory adapter answers the same.
    async fn profile(&self, user: &UserId) -> Result<Option<ProfileRecord>, StoreError> {
        let found = self
            .connection
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT user_id, email, display_name, created_at FROM accounts \
                 WHERE user_id = $1",
                [Value::from(user.as_str().to_owned())],
            ))
            .await
            .map_err(PORT.failing("reading a profile"))?;
        found.as_ref().map(profile_from).transpose()
    }

    /// The account `(issuer, subject)` is linked to, if any.
    async fn linked(&self, issuer: &str, subject: &str) -> Result<Option<UserId>, StoreError> {
        let found = self
            .connection
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT user_id FROM accounts WHERE oidc_issuer = $1 AND oidc_subject = $2",
                [
                    Value::from(issuer.to_owned()),
                    Value::from(subject.to_owned()),
                ],
            ))
            .await
            .map_err(PORT.failing("looking a federated identity up"))?;
        found
            .map(|row| {
                row.try_get::<String>("", "user_id")
                    .map(UserId::new)
                    .map_err(PORT.failing("reading a federated account row"))
            })
            .transpose()
    }

    /// Whether any account holds `email`.
    async fn address_held(&self, email: &str) -> Result<bool, StoreError> {
        let found = self
            .connection
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT 1 AS held FROM accounts WHERE email = $1",
                [Value::from(email.to_owned())],
            ))
            .await
            .map_err(PORT.failing("looking an address up"))?;
        Ok(found.is_some())
    }
}

/// Read one profile projection back.
fn profile_from(row: &sea_orm::QueryResult) -> Result<ProfileRecord, StoreError> {
    let failed = PORT.failing("reading a profile row");
    let user_id: String = row.try_get("", "user_id").map_err(&failed)?;
    let email: Option<String> = row.try_get("", "email").map_err(&failed)?;
    let display_name: Option<String> = row.try_get("", "display_name").map_err(&failed)?;
    let created_at: i64 = row.try_get("", "created_at").map_err(&failed)?;
    Ok(ProfileRecord {
        user_id: UserId::new(user_id),
        email,
        display_name,
        created_at: from_micros(created_at).ok_or_else(|| {
            PORT.undecodable(format!("{created_at}µs is not a representable instant"))
        })?,
    })
}

/// A credential fault is a directory fault: no decision was reached.
fn unavailable(error: CredentialError) -> DirectoryError {
    // A full pool was logged where it refused, and is no fault of the row.
    if !matches!(error, CredentialError::Busy) {
        tracing::error!(%error, "a stored credential could not be processed");
    }
    DirectoryError::Unavailable {
        detail: error.to_string(),
    }
}

/// A store fault is a directory fault, for the same reason.
///
/// [`DirectoryError`] has exactly one variant, and that is the port's decision rather than a
/// simplification here: *"whether the backend was down or merely angry changes nothing about the
/// response"*. The [`StoreError`] distinction is preserved in the log line the mapping already
/// emitted, which is where an operator reads it.
fn store_unavailable(error: StoreError) -> DirectoryError {
    DirectoryError::Unavailable {
        detail: error.to_string(),
    }
}

impl AccountDirectory for PostgresAccounts {
    fn authenticate<'a>(
        &'a self,
        email: &'a str,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication> {
        Box::pin(async move { self.decide("email", email, password).await })
    }

    fn authenticate_user<'a>(
        &'a self,
        user: &'a UserId,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication> {
        Box::pin(async move { self.decide("user_id", user.as_str(), password).await })
    }

    fn account_at<'a>(&'a self, email: &'a str) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT user_id FROM accounts WHERE email = $1",
                    [Value::from(email.to_owned())],
                ))
                .await
                .map_err(PORT.failing("looking an address up"))
                .map_err(store_unavailable)?;
            found
                .map(|row| {
                    row.try_get::<String>("", "user_id")
                        .map(UserId::new)
                        .map_err(PORT.failing("reading an account row"))
                        .map_err(store_unavailable)
                })
                .transpose()
        })
    }
}

impl AccountRegistry for PostgresAccounts {
    fn create<'a>(
        &'a self,
        email: &'a str,
        password: &'a str,
        user: &'a UserId,
        identity_key: &'a [u8],
        at: Timestamp,
    ) -> DirectoryFuture<'a, Registration> {
        Box::pin(async move {
            // Hashed before the statement, so nothing holds a row while Argon2id runs. The cost
            // of that ordering is a hash computed for an address that turns out to be taken,
            // which is the cheap direction to be wrong in.
            let stored = self.credentials.hash(password).await.map_err(unavailable)?;
            // `ON CONFLICT DO NOTHING` on the unique index, so `AlreadyExists` is decided by the
            // index and never by a read followed by a write: two registrations racing on one
            // address must not both believe they own it.
            let inserted = self
                .connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO accounts \
                       (user_id, email, display_name, credential, created_at, updated_at, \
                        identity_key) \
                     VALUES ($1, $2, NULL, $3, $4, $4, $5) \
                     ON CONFLICT (email) DO NOTHING",
                    [
                        Value::from(user.as_str().to_owned()),
                        Value::from(email.to_owned()),
                        Value::from(stored),
                        Value::from(to_micros(at)),
                        Value::from(identity_key.to_vec()),
                    ],
                ))
                .await
                .map_err(PORT.failing("creating an account"))
                .map_err(store_unavailable)?;
            if inserted.rows_affected() == 0 {
                return Ok(Registration::AlreadyExists);
            }
            tracing::info!(%user, "an account was created");
            Ok(Registration::Created(user.clone()))
        })
    }

    fn registered_key<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT identity_key FROM accounts WHERE user_id = $1",
                    [Value::from(user.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing("reading an account's identity anchor"))
                .map_err(store_unavailable)?;
            found
                .map(|row| {
                    row.try_get::<Option<Vec<u8>>>("", "identity_key")
                        .map_err(PORT.failing("reading an account's identity anchor"))
                        .map_err(store_unavailable)
                })
                .transpose()
                .map(Option::flatten)
        })
    }
}

impl FederatedAccounts for PostgresAccounts {
    fn resolve_or_create<'a>(
        &'a self,
        identity: &'a VerifiedIdentity,
        user: &'a UserId,
        at: Timestamp,
    ) -> DirectoryFuture<'a, FederatedLink> {
        Box::pin(async move {
            let address = reserved_address(identity).map(str::to_owned);
            // One statement: the lookup and the insert. The insert runs only when the lookup
            // found nothing, with a null credential and the link, and `ON CONFLICT DO NOTHING`
            // with no target defers to **both** unique indexes — the address and the link — so
            // neither "somebody else holds this verified address" nor "a second callback for the
            // same person got here first" can be decided by a read followed by a write.
            let row = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "WITH existing AS ( \
                       SELECT user_id FROM accounts \
                       WHERE oidc_issuer = $1 AND oidc_subject = $2 \
                     ), inserted AS ( \
                       INSERT INTO accounts \
                         (user_id, email, display_name, credential, created_at, \
                          updated_at, oidc_issuer, oidc_subject) \
                       SELECT $3, $4, NULL, NULL, $5, $5, $1, $2 \
                       WHERE NOT EXISTS (SELECT 1 FROM existing) \
                       ON CONFLICT DO NOTHING \
                       RETURNING user_id \
                     ) \
                     SELECT 'linked' AS outcome, user_id FROM existing \
                     UNION ALL \
                     SELECT 'created' AS outcome, user_id FROM inserted",
                    [
                        Value::from(identity.issuer.clone()),
                        Value::from(identity.subject.clone()),
                        Value::from(user.as_str().to_owned()),
                        Value::String(address.clone()),
                        Value::from(to_micros(at)),
                    ],
                ))
                .await
                .map_err(PORT.failing("resolving a federated identity"))
                .map_err(store_unavailable)?;

            if let Some(row) = row {
                let failed = PORT.failing("reading a federated account row");
                let outcome: String = row
                    .try_get("", "outcome")
                    .map_err(&failed)
                    .map_err(store_unavailable)?;
                let user_id: String = row
                    .try_get("", "user_id")
                    .map_err(&failed)
                    .map_err(store_unavailable)?;
                let user_id = UserId::new(user_id);
                return Ok(if outcome == "created" {
                    tracing::info!(user = %user_id, issuer = %identity.issuer, "created an account for a federated identity");
                    FederatedLink::Created(user_id)
                } else {
                    tracing::debug!(user = %user_id, issuer = %identity.issuer, "a federated identity resolved to its account");
                    FederatedLink::Linked(user_id)
                });
            }

            // Nothing linked and nothing inserted: the insert met a unique index. Which one is
            // read back now, outside the decision — a link that appeared is a concurrent callback
            // for the same person, whose account this is; otherwise the verified address is held.
            if let Some(existing) = self
                .linked(&identity.issuer, &identity.subject)
                .await
                .map_err(store_unavailable)?
            {
                tracing::debug!(user = %existing, issuer = %identity.issuer, "a federated identity resolved to an account a concurrent sign-in created");
                return Ok(FederatedLink::Linked(existing));
            }
            if let Some(email) = &address
                && self.address_held(email).await.map_err(store_unavailable)?
            {
                tracing::info!(issuer = %identity.issuer, "a federated sign-in asserted an address another account holds");
                return Ok(FederatedLink::AddressTaken);
            }
            // The one index left is the primary key: a freshly minted id already held.
            tracing::error!(%user, "a freshly minted account id is already held");
            Err(DirectoryError::Unavailable {
                detail: "a freshly minted account id is already held".to_owned(),
            })
        })
    }

    fn account_of<'a>(
        &'a self,
        identity: &'a VerifiedIdentity,
    ) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            self.linked(&identity.issuer, &identity.subject)
                .await
                .map_err(store_unavailable)
        })
    }
}

impl AccountProfiles for PostgresAccounts {
    fn read<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<ProfileRecord>> {
        Box::pin(async move { self.profile(user).await.map_err(store_unavailable) })
    }

    fn update<'a>(
        &'a self,
        user: &'a UserId,
        update: &'a ProfileUpdate,
    ) -> DirectoryFuture<'a, Option<ProfileRecord>> {
        Box::pin(async move {
            // An empty update is a no-op the route answers with the current profile, and the
            // port says so — which is why it is a read here rather than an `UPDATE` that sets
            // every column to itself.
            let Some(display_name) = update.display_name.clone() else {
                return self.profile(user).await.map_err(store_unavailable);
            };
            // One statement, as the port requires: a caller that read, changed a field and wrote
            // the whole record back would clobber a concurrent edit from another device.
            let updated = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE accounts SET display_name = $2, updated_at = $3 \
                     WHERE user_id = $1 \
                     RETURNING user_id, email, display_name, created_at",
                    [
                        Value::from(user.as_str().to_owned()),
                        Value::from(display_name),
                        Value::from(to_micros(self.clock.now())),
                    ],
                ))
                .await
                .map_err(PORT.failing("updating a profile"))
                .map_err(store_unavailable)?;
            updated
                .as_ref()
                .map(profile_from)
                .transpose()
                .map_err(store_unavailable)
        })
    }
}

impl PasswordChange for PostgresAccounts {
    fn set_password<'a>(
        &'a self,
        user: &'a UserId,
        password: &'a str,
        at: Timestamp,
    ) -> DirectoryFuture<'a, PasswordChanged> {
        Box::pin(async move {
            let stored = self.credentials.hash(password).await.map_err(unavailable)?;
            // `credential IS NOT NULL`: a federated account has no password to replace, and
            // gaining one here would be a password nobody chose at the provider (#460).
            let changed = self
                .connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE accounts \
                     SET credential = $2, updated_at = $3 \
                     WHERE user_id = $1 AND credential IS NOT NULL",
                    [
                        Value::from(user.as_str().to_owned()),
                        Value::from(stored),
                        Value::from(to_micros(at)),
                    ],
                ))
                .await
                .map_err(PORT.failing("replacing a password"))
                .map_err(store_unavailable)?;
            if changed.rows_affected() == 0 {
                return Ok(PasswordChanged::NoSuchAccount);
            }
            tracing::info!(%user, "an account's password was replaced");
            Ok(PasswordChanged::Yes)
        })
    }
}

#[cfg(test)]
mod tests;
