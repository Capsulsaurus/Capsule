//! [`PostgresMembership`] — the durable membership store.
//!
//! # Two tables, one lock
//!
//! `album_rosters` holds the roster the server currently accepts for an album — one row per
//! album, the signed document verbatim — and `album_members` holds one row per account that
//! has ever been on one of that album's rosters. A revoked member keeps their row with
//! `revoked_at_version` and `revoked_epoch` set, because a deleted row would make the blob
//! route's `403` unrenderable (see the module docs).
//!
//! # Why the lock is an advisory lock and not `SELECT … FOR UPDATE`
//!
//! `apply_roster` has to be one critical section against a concurrent publish, and the row it
//! would lock does not exist yet for the album's **first** roster — two first publishes would
//! both read "no roster" and both upsert, and the loser would silently overwrite the winner's
//! row rather than answer `Stale`. A transaction-scoped advisory lock keyed on the album id
//! serialises both cases with one statement, is released by the commit or rollback, and needs
//! no row to exist. Every statement after it runs under the lock, so the read, the comparison
//! and the writes are one operation.
//!
//! # The advisory keyspace is shared, and that costs only serialization
//!
//! `pg_advisory_xact_lock(hashtext($1))` takes a **single-argument** advisory lock, whose key
//! space is the whole database's: `hashtext` is 32 bits, and any other advisory-lock user in
//! the same database — another Capsule adapter, an operator's migration script, an unrelated
//! application sharing the instance — can land on the same key for an entirely different
//! reason. What that costs is *serialization*, never correctness: a collision makes two
//! unrelated operations take turns. It cannot admit two concurrent publishes for one album,
//! because equal album ids always hash equal, which is the only direction this lock is relied
//! on for. If a deployment ever measures contention here, the repair is a two-argument
//! `pg_advisory_xact_lock(classid, objid)` with a class id reserved for this port — not a
//! wider lock and not a different concurrency story.

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, Statement,
    TransactionTrait, Value,
};
use uuid::Uuid;

use super::{
    Listing, MemberRole, Membership, MembershipStore, Revocation, RosterOutcome, RosterRecord,
    grants, precheck, role_from_token, role_token,
};
use crate::moderation::Standing;
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, stored, to_micros};
use crate::store::{AlbumId, StoreError, StoreFuture, UserId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "membership",
    record: "RosterRecord",
};

/// The durable membership store.
#[derive(Debug, Clone)]
pub struct PostgresMembership {
    connection: DatabaseConnection,
}

impl PostgresMembership {
    /// A store over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

/// A version or epoch as the column holds it.
fn counter_to_column(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Rejected {
        store: PORT.store,
        detail: format!("{value} is past what a BIGINT column holds"),
    })
}

/// A version or epoch as the port speaks it.
fn counter_from(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| PORT.undecodable(format!("{value} is not a counter")))
}

/// Begin a transaction, or say why not.
async fn begin(connection: &DatabaseConnection) -> Result<DatabaseTransaction, StoreError> {
    connection
        .begin()
        .await
        .map_err(PORT.failing("opening a transaction"))
}

/// Commit, or say why not.
async fn commit(transaction: DatabaseTransaction) -> Result<(), StoreError> {
    transaction
        .commit()
        .await
        .map_err(PORT.failing("committing a transaction"))
}

/// The roster row for `album`, read through `connection`.
async fn roster_of<C: ConnectionTrait>(
    connection: &C,
    album: &AlbumId,
) -> Result<Option<RosterRecord>, StoreError> {
    let Some(row) = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT roster_version, amk_epoch, attested_by_device, received_at, document \
             FROM album_rosters WHERE album_id = $1",
            [Value::from(album.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("reading an album's roster"))?
    else {
        return Ok(None);
    };
    let failed = PORT.failing("reading an album's roster");
    let roster_version: i64 = row.try_get("", "roster_version").map_err(&failed)?;
    let amk_epoch: i64 = row.try_get("", "amk_epoch").map_err(&failed)?;
    let attested_by_device: String = row.try_get("", "attested_by_device").map_err(&failed)?;
    let received_at: i64 = row.try_get("", "received_at").map_err(&failed)?;
    let document: Vec<u8> = row.try_get("", "document").map_err(&failed)?;
    Ok(Some(RosterRecord {
        album_id: album.clone(),
        roster_version: counter_from(roster_version)?,
        amk_epoch: counter_from(amk_epoch)?,
        attested_by_device: Uuid::parse_str(&attested_by_device)
            .map_err(|_| PORT.undecodable(format!("`{attested_by_device}` is not a device id")))?,
        received_at: from_micros(received_at).ok_or_else(|| {
            PORT.undecodable(format!("{received_at}µs is not a representable instant"))
        })?,
        document,
    }))
}

/// The accounts live on `album`'s roster, read through `connection`.
///
/// Read under the album's lock by `apply_roster`, so the set a removal is judged against is the
/// set the write would replace.
async fn live_members<C: ConnectionTrait>(
    connection: &C,
    album: &AlbumId,
) -> Result<Vec<UserId>, StoreError> {
    let rows = connection
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT user_id FROM album_members \
             WHERE album_id = $1 AND revoked_at_version IS NULL",
            [Value::from(album.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("reading an album's live members"))?;
    let failed = PORT.failing("reading an album's live members");
    rows.iter()
        .map(|row| {
            row.try_get::<String>("", "user_id")
                .map(UserId::new)
                .map_err(&failed)
        })
        .collect()
}

/// What `user` is to `album`, read through `connection`.
async fn membership_through<C: ConnectionTrait>(
    connection: &C,
    album: &AlbumId,
    user: &UserId,
) -> Result<Membership, StoreError> {
    let Some(row) = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT role, granted_epoch, revoked_at_version, revoked_epoch \
             FROM album_members WHERE album_id = $1 AND user_id = $2",
            [
                Value::from(album.as_str().to_owned()),
                Value::from(user.as_str().to_owned()),
            ],
        ))
        .await
        .map_err(PORT.failing("reading a membership"))?
    else {
        return Ok(Membership::Never);
    };
    let failed = PORT.failing("reading a membership");
    let role: String = row.try_get("", "role").map_err(&failed)?;
    // Validated on every row, revoked ones included: a stored fact is read as a fact,
    // and a token no version of this server wrote is corruption whichever row holds it.
    let role = role_from_token(&role)
        .ok_or_else(|| PORT.undecodable(format!("`{role}` is not a member role")))?;
    let granted_epoch: i64 = row.try_get("", "granted_epoch").map_err(&failed)?;
    let revoked_at_version: Option<i64> = row.try_get("", "revoked_at_version").map_err(&failed)?;
    let revoked_epoch: Option<i64> = row.try_get("", "revoked_epoch").map_err(&failed)?;
    Ok(match (revoked_at_version, revoked_epoch) {
        (Some(at_version), Some(at_epoch)) => Membership::Revoked(Revocation {
            at_version: counter_from(at_version)?,
            at_epoch: counter_from(at_epoch)?,
        }),
        (None, None) => Membership::Member {
            role,
            granted_epoch: counter_from(granted_epoch)?,
        },
        // The two revocation columns are written together; one without the other is a
        // row this server did not write.
        _ => {
            return Err(PORT.undecodable("a member row carries half a revocation".to_owned()));
        }
    })
}

/// What `user` is to `album`, held still until `transaction` ends.
///
/// Takes the lock [`PostgresMembership::apply_roster`](MembershipStore::apply_roster) takes, in
/// shared mode: a roster publish waits for this transaction, and two readers never wait for each
/// other.
pub(crate) async fn membership_held(
    transaction: &DatabaseTransaction,
    album: &AlbumId,
    user: &UserId,
) -> Result<Membership, StoreError> {
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_advisory_xact_lock_shared(hashtext($1))",
            [Value::from(album.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("holding an album's roster"))?;
    membership_through(transaction, album, user).await
}

/// [`MembershipStore::apply_roster`] and [`MembershipStore::apply_roster_by`], one transaction.
async fn apply(
    connection: &DatabaseConnection,
    roster: RosterRecord,
    members: Vec<(UserId, MemberRole)>,
    owner: Option<&UserId>,
) -> Result<RosterOutcome, StoreError> {
    let transaction = begin(connection).await?;

    // The owner's standing first, and held: a suspension commits wholly before this is decided
    // or wholly after this commits. Standing, then the album's roster, in every writer that
    // takes both.
    let standing = match owner {
        Some(owner) => crate::moderation::postgres::standing_held(&transaction, owner).await?,
        None => Standing::Active,
    };

    // The critical section starts here: everything below runs under the album's lock,
    // and the lock is released with the transaction.
    //
    // `hashtext` is 32 bits in a key space shared with every other advisory-lock user in
    // this database, so an unrelated caller can collide with an album. The cost of a
    // collision is serialization and nothing else — two unrelated operations take turns
    // — because equal album ids always hash equal, which is the only guarantee this lock
    // is asked for. See the module docs for the two-argument repair if it ever matters.
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtext($1))",
            [Value::from(roster.album_id.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("locking an album's roster"))?;

    let held = roster_of(&transaction, &roster.album_id).await?;
    let live = live_members(&transaction, &roster.album_id).await?;
    if let Some(outcome) = precheck(held.as_ref(), &live, &roster, &members) {
        // Nothing to write; the rollback releases the lock.
        return Ok(outcome);
    }

    if !standing.may_write() {
        for (user, role) in &members {
            let held = membership_through(&transaction, &roster.album_id, user).await?;
            if grants(&held, *role) {
                return Ok(RosterOutcome::Suspended);
            }
        }
    }

    // Column widths are decided **after** the port's own rule, never before it. A version
    // past what a `BIGINT` holds is exactly the wedge `precheck`'s window refuses, and
    // converting first would answer it as this adapter's storage failure — a `503` where
    // the in-memory store answers a typed refusal, which is the divergence the shared
    // conformance suite exists to catch. Anything that reaches here is inside the window
    // above a version this column already held, so these conversions are a guard on an
    // earlier check's promise rather than a decision.
    let roster_version = counter_to_column(roster.roster_version)?;
    let amk_epoch = counter_to_column(roster.amk_epoch)?;

    let roster = RosterRecord {
        received_at: stored(roster.received_at),
        ..roster
    };
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO album_rosters \
               (album_id, roster_version, amk_epoch, attested_by_device, received_at, \
                document) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (album_id) DO UPDATE SET \
               roster_version = EXCLUDED.roster_version, \
               amk_epoch = EXCLUDED.amk_epoch, \
               attested_by_device = EXCLUDED.attested_by_device, \
               received_at = EXCLUDED.received_at, \
               document = EXCLUDED.document",
            [
                Value::from(roster.album_id.as_str().to_owned()),
                Value::from(roster_version),
                Value::from(amk_epoch),
                Value::from(roster.attested_by_device.to_string()),
                Value::from(to_micros(roster.received_at)),
                Value::from(roster.document.clone()),
            ],
        ))
        .await
        .map_err(PORT.failing("replacing an album's roster"))?;

    // Everyone live who is not on the new list vanished at this version and epoch. The
    // list is bound as a text array so one statement covers any roster size.
    let listed: Vec<String> = members
        .iter()
        .map(|(user, _)| user.as_str().to_owned())
        .collect();
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE album_members \
             SET revoked_at_version = $2, revoked_epoch = $3 \
             WHERE album_id = $1 AND revoked_at_version IS NULL \
               AND NOT (user_id = ANY($4))",
            [
                Value::from(roster.album_id.as_str().to_owned()),
                Value::from(roster_version),
                Value::from(amk_epoch),
                Value::from(listed),
            ],
        ))
        .await
        .map_err(PORT.failing("revoking the members a roster omits"))?;

    // One statement per listed member, so a user listed twice is taken once, last entry
    // winning, exactly as the in-memory store's map does. A continuing member keeps
    // their grant and takes the new role; a new or re-admitted one gets a fresh grant.
    for (user, role) in members {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO album_members \
                   (album_id, user_id, role, since_version, granted_epoch, \
                    revoked_at_version, revoked_epoch) \
                 VALUES ($1, $2, $3, $4, $5, NULL, NULL) \
                 ON CONFLICT (album_id, user_id) DO UPDATE SET \
                   role = EXCLUDED.role, \
                   since_version = CASE \
                     WHEN album_members.revoked_at_version IS NULL \
                     THEN album_members.since_version ELSE EXCLUDED.since_version END, \
                   granted_epoch = CASE \
                     WHEN album_members.revoked_at_version IS NULL \
                     THEN album_members.granted_epoch ELSE EXCLUDED.granted_epoch END, \
                   revoked_at_version = NULL, \
                   revoked_epoch = NULL",
                [
                    Value::from(roster.album_id.as_str().to_owned()),
                    Value::from(user.as_str().to_owned()),
                    Value::from(role_token(role).to_owned()),
                    Value::from(roster_version),
                    Value::from(amk_epoch),
                ],
            ))
            .await
            .map_err(PORT.failing("recording a roster member"))?;
    }

    commit(transaction).await?;
    tracing::info!(
        album = %roster.album_id,
        roster_version = roster.roster_version,
        amk_epoch = roster.amk_epoch,
        "an album roster was applied"
    );
    Ok(RosterOutcome::Applied(roster))
}

impl MembershipStore for PostgresMembership {
    fn apply_roster(
        &self,
        roster: RosterRecord,
        members: Vec<(UserId, MemberRole)>,
    ) -> StoreFuture<'_, RosterOutcome> {
        Box::pin(async move { apply(&self.connection, roster, members, None).await })
    }

    fn apply_roster_by<'a>(
        &'a self,
        owner: &'a UserId,
        roster: RosterRecord,
        members: Vec<(UserId, MemberRole)>,
    ) -> StoreFuture<'a, RosterOutcome> {
        Box::pin(async move { apply(&self.connection, roster, members, Some(owner)).await })
    }

    fn membership<'a>(
        &'a self,
        album: &'a AlbumId,
        user: &'a UserId,
    ) -> StoreFuture<'a, Membership> {
        Box::pin(async move { membership_through(&self.connection, album, user).await })
    }

    fn current_roster<'a>(&'a self, album: &'a AlbumId) -> StoreFuture<'a, Option<RosterRecord>> {
        Box::pin(async move { roster_of(&self.connection, album).await })
    }

    fn listings<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<Listing>> {
        Box::pin(async move {
            let doing = "reading an account's albums";
            let rows = self
                .connection
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT album_id, revoked_at_version IS NULL AS live \
                     FROM album_members WHERE user_id = $1 ORDER BY album_id",
                    [Value::from(user.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing(doing))?;
            let failed = PORT.failing(doing);
            rows.iter()
                .map(|row| {
                    Ok(Listing {
                        album: AlbumId::new(
                            row.try_get::<String>("", "album_id").map_err(&failed)?,
                        ),
                        live: row.try_get("", "live").map_err(&failed)?,
                    })
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests;
