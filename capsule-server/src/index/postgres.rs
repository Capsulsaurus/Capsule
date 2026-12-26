//! [`PostgresAssetIndex`] — the durable asset index (#402).
//!
//! # The one thing this adapter exists to get right
//!
//! A sequence number is allocated **inside the same critical section that makes its row
//! readable**. The in-memory double gets that from holding one mutex across both writes; this
//! gets it from a row lock held to commit, which is the structure `index/mod.rs` designed the
//! port around and the one a single-process conformance suite cannot prove. Every mutating
//! operation here is one `BEGIN … COMMIT` that takes `SELECT … FOR UPDATE` on the asset row
//! first, mints from `owner_sequences` inside it, and commits both together. A lifecycle op
//! and a create's manifest landing additionally take a transaction-scoped advisory lock on the
//! **album** before reading its epoch (invariant 18), because that mark is a fact about sibling
//! rows the asset lock does not cover.
//!
//! `owner_sequences` is a **counter row**, never a Postgres `SEQUENCE` or a `bigserial`.
//! `nextval` is deliberately non-transactional: it hands 5 and 6 to two concurrent
//! finalizations and does not roll back, so a reader who sees 6 commit first can page past 5
//! forever. `index/mod.rs` names that as the whole of the single-sequence design, and a counter
//! row updated by the allocating transaction makes allocation order equal commit order.
//!
//! # Why the mutations are written in Rust rather than in SQL
//!
//! Each write hydrates the whole [`AssetRow`] under the lock, applies the same free functions
//! the in-memory adapter applies (`is_singular`, `set_singular`,
//! [`AssetRow::is_publishable`]), and writes the row back before committing. The alternative —
//! expressing the state machine as a chain of `UPDATE … WHERE` statements — would be a *second*
//! statement of rules the port already fixes, in a language where the conformance suite cannot
//! see it. The lock is held for the length of one small in-memory computation, and the rules
//! that decide what a row becomes stay in one place for both adapters.
//!
//! # What is a query and never a stored number
//!
//! [`AssetIndex::reference_count`] is a `COUNT(*)`. design/filesystem/server.md fixes that: a
//! blob's reference count is derived from the rows that name it, because a counter is a second
//! copy of a derivable fact and a counter that drifts low deletes a live blob. Superseded
//! manifests count, or the collector reclaims the server's own rebuttal evidence.

use std::collections::BTreeSet;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use jiff::Timestamp;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend,
    IsolationLevel, Statement, TransactionTrait, Value,
};

use super::authority::{AuthorityFault, WritePrecondition};
use super::{
    AssetIndex, AssetRow, AssetState, BlobOutcome, BlobRecord, BlobRef, BlobReference, Custody,
    FeedEntry, FeedPosition, HoldOutcome, IndexFuture, LifecycleOp, Loss, LossRecord, NamedBlobs,
    OpAction, OpOutcome, PendingAsset, PurgeOutcome, Receipted, Reservation, RestoreOutcome,
    Sequence, ServingHold, SizeRepair, create_epoch, entry_for, is_singular, set_singular,
};
use crate::attestation;
use crate::blob::ContentAddress;
use crate::ledger::LedgerHead;
use crate::postgres::address;
use crate::postgres::error::Port;
use crate::postgres::time::{from_micros, stored, to_micros};
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, StoreError, UserId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "asset-index",
    record: "AssetRow",
};

/// The durable asset index.
#[derive(Debug, Clone)]
pub struct PostgresAssetIndex {
    connection: DatabaseConnection,
}

impl PostgresAssetIndex {
    /// An index over `connection`.
    ///
    /// The schema is **not** applied here: `capsule-server` cannot link the migrator, and
    /// `postgres::assert_schema_current` is what refuses to boot against a database that has not
    /// been migrated.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

// -------------------------------------------------------------------------------------------
// Column encodings
//
// Every enum crosses the boundary as its own stable wire token rather than as an ordinal, for
// the reason the tokens exist at all: an ordinal is a number whose meaning lives in the order of
// a Rust `enum`, and inserting a variant would silently re-label every stored row.
// -------------------------------------------------------------------------------------------

/// The token an [`AssetState`] is stored as.
fn state_token(state: AssetState) -> &'static str {
    match state {
        AssetState::Pending => "pending",
        AssetState::Visible => "visible",
        AssetState::Tombstoned => "tombstoned",
    }
}

/// Read a stored state back, or say the row is undecodable.
fn state_from(token: &str) -> Result<AssetState, StoreError> {
    match token {
        "pending" => Ok(AssetState::Pending),
        "visible" => Ok(AssetState::Visible),
        "tombstoned" => Ok(AssetState::Tombstoned),
        other => Err(PORT.undecodable(format!("`{other}` is not an asset state"))),
    }
}

/// Read a stored hold back.
fn hold_from(token: Option<String>) -> Result<Option<ServingHold>, StoreError> {
    match token.as_deref() {
        None => Ok(None),
        Some("takedown") => Ok(Some(ServingHold::Takedown)),
        Some("legal_hold") => Ok(Some(ServingHold::LegalHold)),
        Some(other) => Err(PORT.undecodable(format!("`{other}` is not a serving hold"))),
    }
}

/// Read a stored blob role back.
fn role_from(token: &str) -> Result<BlobRole, StoreError> {
    BlobRole::from_token(token)
        .ok_or_else(|| PORT.undecodable(format!("`{token}` is not a blob role")))
}

/// Read a stored instant back.
fn instant_from(micros: i64) -> Result<Timestamp, StoreError> {
    from_micros(micros)
        .ok_or_else(|| PORT.undecodable(format!("{micros}µs is not a representable instant")))
}

/// Read a stored chain head back.
fn hash_from(bytes: Option<Vec<u8>>) -> Result<Option<Hash32>, StoreError> {
    let Some(bytes) = bytes else { return Ok(None) };
    let sized: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        PORT.undecodable(format!(
            "a stored chain head is {} bytes rather than 32",
            bytes.len()
        ))
    })?;
    Ok(Some(Hash32::from_bytes(sized)))
}

/// A sequence number as the port speaks it.
///
/// Sequence numbers are `u64` above this boundary and `BIGINT` below it. The conversion is
/// fallible in exactly one direction, and a negative one in the column is a corrupt row rather
/// than a number to clamp.
fn sequence_from(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| PORT.undecodable(format!("{value} is not a sequence number")))
}

/// A ledger position as the column holds it.
fn sequence_to(seq: u64) -> Result<i64, StoreError> {
    i64::try_from(seq).map_err(|_| StoreError::Rejected {
        store: PORT.store,
        detail: format!("ledger position {seq} is past what a BIGINT column holds"),
    })
}

/// A byte count as the column holds it.
fn size_to_column(size: u64) -> Result<i64, StoreError> {
    i64::try_from(size).map_err(|_| StoreError::Rejected {
        store: PORT.store,
        detail: format!("{size} bytes is past what a BIGINT column holds"),
    })
}

/// A byte count as the port speaks it.
fn size_from(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| PORT.undecodable(format!("{value} is not a byte count")))
}

// -------------------------------------------------------------------------------------------
// Reading a row back
// -------------------------------------------------------------------------------------------

/// Every column of `assets`, in the order every `SELECT` below lists them.
const ASSET_COLUMNS: &str = "asset_id, owner_id, album_id, protocol_version, crypto_suite_id, \
                             state, hold, sync_seq, first_seq, album_seq, album_first_seq, chain_head, amk_version, \
                             named_original, named_metadata, \
                             retention_until, created_by, created_at, updated_at";

/// Every holder of the address `$1`, for [`PostgresAssetIndex::find_references`].
///
/// The holders are chosen by `asset_id IN (… UNION …)` over `asset_blobs` and
/// `asset_superseded`, each probed through its own index on `address`
/// (`idx_asset_blobs_address`, `idx_asset_superseded_address`), so the read costs the holders
/// it finds rather than the table: the serving path runs it on every `GET /v1/blob`, for any
/// authenticated caller. Two correlated `EXISTS` joined by `OR` cannot be pulled up into a
/// join, so Postgres would evaluate them per row of a full scan of `assets`. A test asserts
/// the plan (`find_references_probes_the_address_indexes`).
///
/// The role subquery picks the first role in `BlobRole`'s order, which is what the in-memory
/// adapter's `find` over role-sorted blobs picks when one asset holds the same address in two
/// roles. An asset that names the address only in its superseded chain holds it as a
/// provenance record, so the role falls back to `provenance`.
const FIND_REFERENCES_SQL: &str = "SELECT a.asset_id, a.owner_id, a.album_id, a.state, a.hold, \
       a.retention_until, \
       COALESCE((SELECT b.role FROM asset_blobs b \
        WHERE b.asset_id = a.asset_id AND b.address = $1 \
        ORDER BY CASE b.role WHEN 'original' THEN 0 WHEN 'derivative' THEN 1 \
          WHEN 'metadata' THEN 2 WHEN 'provenance' THEN 3 WHEN 'backup' THEN 4 \
          ELSE 5 END \
        LIMIT 1), 'provenance') AS role, \
       EXISTS (SELECT 1 FROM asset_blobs o \
        WHERE o.asset_id = a.asset_id AND o.role = 'original') AS original_held \
     FROM assets a \
     WHERE a.state IN ('visible', 'tombstoned') AND a.asset_id IN ( \
       SELECT b.asset_id FROM asset_blobs b WHERE b.address = $1 \
       UNION SELECT s.asset_id FROM asset_superseded s WHERE s.address = $1) \
     ORDER BY a.state = 'tombstoned', a.asset_id COLLATE \"C\"";

/// Turn one `assets` row into an [`AssetRow`] with empty collections.
///
/// The blobs and the superseded chain are loaded separately, so a page of rows costs three
/// queries rather than three per row.
fn asset_without_collections(row: &sea_orm::QueryResult) -> Result<AssetRow, StoreError> {
    let column = PORT.failing("reading an asset row");
    let asset_id: String = row.try_get("", "asset_id").map_err(&column)?;
    let owner_id: String = row.try_get("", "owner_id").map_err(&column)?;
    let album_id: String = row.try_get("", "album_id").map_err(&column)?;
    let protocol_version: String = row.try_get("", "protocol_version").map_err(&column)?;
    let crypto_suite_id: i32 = row.try_get("", "crypto_suite_id").map_err(&column)?;
    let state: String = row.try_get("", "state").map_err(&column)?;
    let hold: Option<String> = row.try_get("", "hold").map_err(&column)?;
    let sync_seq: Option<i64> = row.try_get("", "sync_seq").map_err(&column)?;
    let first_seq: Option<i64> = row.try_get("", "first_seq").map_err(&column)?;
    let album_seq: Option<i64> = row.try_get("", "album_seq").map_err(&column)?;
    let album_first_seq: Option<i64> = row.try_get("", "album_first_seq").map_err(&column)?;
    let chain_head: Option<Vec<u8>> = row.try_get("", "chain_head").map_err(&column)?;
    let amk_version: i64 = row.try_get("", "amk_version").map_err(&column)?;
    let named_original: Option<ContentAddress> =
        row.try_get("", "named_original").map_err(&column)?;
    let named_metadata: Option<ContentAddress> =
        row.try_get("", "named_metadata").map_err(&column)?;
    let retention_until: Option<i64> = row.try_get("", "retention_until").map_err(&column)?;
    let created_by: Option<String> = row.try_get("", "created_by").map_err(&column)?;
    let created_at: i64 = row.try_get("", "created_at").map_err(&column)?;
    let updated_at: i64 = row.try_get("", "updated_at").map_err(&column)?;

    Ok(AssetRow {
        asset_id: AssetId::new(asset_id),
        owner_id: OwnerId::new(owner_id),
        album_id: AlbumId::new(album_id),
        protocol_version,
        crypto_suite_id: u16::try_from(crypto_suite_id)
            .map_err(|_| PORT.undecodable(format!("{crypto_suite_id} is not a crypto suite id")))?,
        created_by: created_by.map(UserId::new),
        state: state_from(&state)?,
        blobs: Vec::new(),
        first_seq: first_seq.map(sequence_from).transpose()?,
        sync_seq: sync_seq.map(sequence_from).transpose()?,
        album_first_seq: album_first_seq.map(sequence_from).transpose()?,
        album_seq: album_seq.map(sequence_from).transpose()?,
        chain_head: hash_from(chain_head)?,
        amk_version: sequence_from(amk_version)?,
        // A manifest always names an original, so the pair is present exactly when one was
        // accepted with its names.
        named: named_original.map(|original| NamedBlobs {
            original: Some(original),
            metadata: named_metadata,
        }),
        superseded: Vec::new(),
        hold: hold_from(hold)?,
        retention_until: retention_until.map(instant_from).transpose()?,
        created_at: instant_from(created_at)?,
        updated_at: instant_from(updated_at)?,
    })
}

/// Fill in `row`'s blobs and superseded chain.
async fn load_collections<C: ConnectionTrait>(
    connection: &C,
    row: &mut AssetRow,
) -> Result<(), StoreError> {
    let key = Value::from(row.asset_id.as_str().to_owned());

    let blobs = connection
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT role, address, size FROM asset_blobs WHERE asset_id = $1",
            [key.clone()],
        ))
        .await
        .map_err(PORT.failing("reading an asset's blobs"))?;
    for blob in &blobs {
        let role: String = blob
            .try_get("", "role")
            .map_err(PORT.failing("reading a blob role"))?;
        let address: ContentAddress = blob
            .try_get("", "address")
            .map_err(PORT.failing("reading a blob address"))?;
        let size: i64 = blob
            .try_get("", "size")
            .map_err(PORT.failing("reading a blob size"))?;
        row.blobs.push(BlobRef {
            role: role_from(&role)?,
            address,
            size: size_from(size)?,
        });
    }
    // The port contracts role-then-address order and a `Vec` will not sort itself, so two
    // adapters that accepted the same blobs hold the same row.
    row.blobs.sort();

    let superseded = connection
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT address FROM asset_superseded WHERE asset_id = $1 ORDER BY position",
            [key],
        ))
        .await
        .map_err(PORT.failing("reading an asset's superseded manifests"))?;
    for held in &superseded {
        let address: ContentAddress = held
            .try_get("", "address")
            .map_err(PORT.failing("reading a superseded address"))?;
        row.superseded.push(address);
    }

    Ok(())
}

/// The whole row for `asset`, or `None`.
async fn hydrate<C: ConnectionTrait>(
    connection: &C,
    asset: &AssetId,
) -> Result<Option<AssetRow>, StoreError> {
    let found = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!("SELECT {ASSET_COLUMNS} FROM assets WHERE asset_id = $1"),
            [Value::from(asset.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("reading an asset row"))?;
    let Some(found) = found else { return Ok(None) };
    let mut row = asset_without_collections(&found)?;
    load_collections(connection, &mut row).await?;
    Ok(Some(row))
}

/// The whole row for `asset`, with its row locked until the transaction commits.
///
/// `FOR UPDATE` is what makes the sequence mint below it commit-ordered: two finalizations for
/// one asset serialize here, and the number the second one gets is allocated after the first has
/// committed rather than beside it.
async fn hydrate_locked(
    transaction: &DatabaseTransaction,
    asset: &AssetId,
) -> Result<Option<AssetRow>, StoreError> {
    let found = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!("SELECT {ASSET_COLUMNS} FROM assets WHERE asset_id = $1 FOR UPDATE"),
            [Value::from(asset.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("locking an asset row"))?;
    let Some(found) = found else { return Ok(None) };
    let mut row = asset_without_collections(&found)?;
    load_collections(transaction, &mut row).await?;
    Ok(Some(row))
}

/// Hydrate each of `rows`' collections, in order.
async fn load_all_collections<C: ConnectionTrait>(
    connection: &C,
    rows: &mut [AssetRow],
) -> Result<(), StoreError> {
    for row in rows {
        load_collections(connection, row).await?;
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------
// Writing a row back
// -------------------------------------------------------------------------------------------

/// Which of the blobs `rows` name are lost and not repaired.
async fn lost_among<C: ConnectionTrait>(
    connection: &C,
    rows: &[AssetRow],
) -> Result<BTreeSet<ContentAddress>, StoreError> {
    let named = || rows.iter().flat_map(|row| &row.blobs);
    if named().next().is_none() {
        return Ok(BTreeSet::new());
    }
    connection
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT address FROM lost_blobs WHERE repaired_at IS NULL AND address = ANY($1)",
            [address::array(named().map(|blob| &blob.address))],
        ))
        .await
        .map_err(PORT.failing("reading which blobs are lost"))?
        .iter()
        .map(|row| {
            row.try_get("", "address")
                .map_err(PORT.failing("reading which blobs are lost"))
        })
        .collect()
}

/// How long a replayed manifest is answered from its own row, with the numbers it was given.
const REPLAY_ROW: jiff::SignedDuration = jiff::SignedDuration::from_hours(30 * 24);

/// A replay older than [`REPLAY_ROW`]: the manifest is the asset's chain head, or one the chain
/// moved past. Its own numbers are gone with its row, so the answer is where the asset stands
/// now, which a client that catches up to it has passed the manifest on the way to.
fn chain_holds(row: &AssetRow, op: &LifecycleOp) -> Option<OpOutcome> {
    if row.chain_head != Some(op.manifest_hash) && !row.superseded.contains(&op.provenance.address)
    {
        return None;
    }
    let position = row.position()?;
    tracing::info!(
        asset = %op.asset_id,
        action = op.action.as_str(),
        "an old lifecycle write was replayed; its chain already holds it"
    );
    Some(OpOutcome::Replayed {
        sync_seq: position.owner,
        album_seq: position.album,
    })
}

/// Move every published row that names `address` to the head of its feeds.
///
/// It locks as every other writer does, rows before albums before counters, and each kind in
/// order, because this one takes more than one of each.
async fn publish_again(
    transaction: &DatabaseTransaction,
    address: &ContentAddress,
) -> Result<usize, StoreError> {
    let holders = transaction
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT DISTINCT asset_id FROM asset_blobs WHERE address = $1 ORDER BY asset_id",
            [Value::from(address)],
        ))
        .await
        .map_err(PORT.failing("listing the assets that name a blob"))?;
    let mut rows = Vec::with_capacity(holders.len());
    for holder in &holders {
        let asset: String = holder
            .try_get("", "asset_id")
            .map_err(PORT.failing("listing the assets that name a blob"))?;
        let Some(row) = hydrate_locked(transaction, &AssetId::new(asset)).await? else {
            continue;
        };
        if row.sync_seq.is_some() && row.blobs.iter().any(|blob| &blob.address == address) {
            rows.push(row);
        }
    }
    let albums: BTreeSet<&AlbumId> = rows.iter().map(|row| &row.album_id).collect();
    for album in albums {
        lock_album(transaction, album).await?;
    }
    for row in &mut rows {
        let minted = mint(transaction, row).await?;
        row.move_to(minted);
        persist(transaction, row).await?;
    }
    Ok(rows.len())
}

/// Allocate the next number of `row`'s album and of its owner, inside the caller's transaction.
///
/// The upsert is the allocation: the row is created at 1 on a first publication and incremented
/// under the transaction's lock afterwards, so allocation order is commit order and the skip
/// window a `SEQUENCE` produces is not expressible. Numbers start at 1 so that a fresh client's
/// cursor and "I have seen nothing" are the same value.
///
/// The album's index lock first, then the album's counter, then the owner's: every writer that
/// takes more than one takes them in that order, so none waits on another that waits on it. The
/// lock is re-entrant within a transaction that already read the album's epoch under it.
async fn mint(
    transaction: &DatabaseTransaction,
    row: &AssetRow,
) -> Result<FeedPosition, StoreError> {
    lock_album(transaction, &row.album_id).await?;
    let album = next_of(transaction, Counter::Album(&row.owner_id, &row.album_id)).await?;
    let owner = next_of(transaction, Counter::Owner(&row.owner_id)).await?;
    Ok(FeedPosition { owner, album })
}

/// A sequence's counter row.
#[derive(Clone, Copy)]
enum Counter<'a> {
    /// The owner's.
    Owner(&'a OwnerId),
    /// One album's.
    Album(&'a OwnerId, &'a AlbumId),
}

impl Counter<'_> {
    /// The upsert that sets the counter to `update`, inserting it at the value bound last, and
    /// the key it binds first.
    fn upsert(self, update: &str) -> (String, Vec<Value>) {
        let (table, columns, key) = match self {
            Self::Owner(owner) => ("owner_sequences", "owner_id", vec![owner.as_str()]),
            Self::Album(owner, album) => (
                "album_sequences",
                "owner_id, album_id",
                vec![owner.as_str(), album.as_str()],
            ),
        };
        let binds: Vec<String> = (1..=key.len() + 1).map(|n| format!("${n}")).collect();
        (
            format!(
                "INSERT INTO {table} AS held ({columns}, next_seq) VALUES ({}) \
                 ON CONFLICT ({columns}) DO UPDATE SET next_seq = {update} RETURNING next_seq",
                binds.join(", ")
            ),
            key.into_iter()
                .map(|part| Value::from(part.to_owned()))
                .collect(),
        )
    }
}

/// Allocate `counter`'s next number.
async fn next_of(
    transaction: &DatabaseTransaction,
    counter: Counter<'_>,
) -> Result<u64, StoreError> {
    let (sql, mut values) = counter.upsert("held.next_seq + EXCLUDED.next_seq");
    values.push(Value::from(1_i64));
    let minted = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .map_err(PORT.failing("allocating a sequence number"))?
        .ok_or_else(|| StoreError::Rejected {
            store: PORT.store,
            detail: "the sequence allocation returned no row".to_owned(),
        })?;
    let next: i64 = minted
        .try_get("", "next_seq")
        .map_err(PORT.failing("reading an allocated sequence number"))?;
    sequence_from(next)
}

/// Raise `counter` to at least `seq`.
async fn raise(
    transaction: &DatabaseTransaction,
    counter: Counter<'_>,
    seq: u64,
) -> Result<(), StoreError> {
    let (sql, mut values) = counter.upsert("GREATEST(held.next_seq, EXCLUDED.next_seq)");
    values.push(Value::from(seq as i64));
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .map_err(PORT.failing("raising an allocator past a restored row"))?;
    Ok(())
}

/// Write `row`'s mutable columns, blobs and superseded chain back.
///
/// Whole-collection replacement rather than a diff, and deliberately: the row is locked, the
/// collections are a handful of entries, and a diff would be a second description of what the
/// mutation did — one that can disagree with the row the caller is about to return.
async fn persist(transaction: &DatabaseTransaction, row: &AssetRow) -> Result<(), StoreError> {
    let asset = Value::from(row.asset_id.as_str().to_owned());
    let named = |role: fn(&NamedBlobs) -> Option<&ContentAddress>| {
        address::optional(row.named.as_ref().and_then(role))
    };
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE assets SET state = $2, hold = $3, sync_seq = $4, first_seq = $5, \
             chain_head = $6, amk_version = $7, retention_until = $8, updated_at = $9, \
             named_original = $10, named_metadata = $11, album_seq = $12, \
             album_first_seq = $13 \
             WHERE asset_id = $1",
            [
                asset.clone(),
                Value::from(state_token(row.state).to_owned()),
                Value::from(row.hold.map(|hold| hold.as_str().to_owned())),
                Value::from(row.sync_seq.map(|seq| seq as i64)),
                Value::from(row.first_seq.map(|seq| seq as i64)),
                Value::from(row.chain_head.map(|head| head.as_bytes().to_vec())),
                Value::from(row.amk_version as i64),
                Value::from(row.retention_until.map(to_micros)),
                Value::from(to_micros(row.updated_at)),
                named(|named| named.original.as_ref()),
                named(|named| named.metadata.as_ref()),
                Value::from(row.album_seq.map(|seq| seq as i64)),
                Value::from(row.album_first_seq.map(|seq| seq as i64)),
            ],
        ))
        .await
        .map_err(PORT.failing("updating an asset row"))?;

    let mut dropped = cleared(
        transaction,
        "DELETE FROM asset_blobs WHERE asset_id = $1 RETURNING address",
        &asset,
    )
    .await?;
    for blob in &row.blobs {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO asset_blobs (asset_id, role, address, size) VALUES ($1, $2, $3, $4)",
                [
                    asset.clone(),
                    Value::from(blob.role.as_str().to_owned()),
                    Value::from(&blob.address),
                    Value::from(size_to_column(blob.size)?),
                ],
            ))
            .await
            .map_err(PORT.failing("recording an asset's blob"))?;
    }

    dropped.append(
        &mut cleared(
            transaction,
            "DELETE FROM asset_superseded WHERE asset_id = $1 RETURNING address",
            &asset,
        )
        .await?,
    );
    for (position, address) in row.superseded.iter().enumerate() {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "INSERT INTO asset_superseded (asset_id, position, address) VALUES ($1, $2, $3)",
                [
                    asset.clone(),
                    Value::from(position as i64),
                    Value::from(address),
                ],
            ))
            .await
            .map_err(PORT.failing("recording a superseded manifest"))?;
    }

    for kept in row.references() {
        dropped.remove(kept);
    }
    remember_let_go(transaction, &dropped).await?;
    tracing::debug!(asset = %row.asset_id, addresses = dropped.len(), "an asset let addresses go");
    Ok(())
}

/// Record that an asset let go of each of `addresses`.
async fn remember_let_go<C: ConnectionTrait>(
    connection: &C,
    addresses: &BTreeSet<ContentAddress>,
) -> Result<(), StoreError> {
    if addresses.is_empty() {
        return Ok(());
    }
    // In address order, so that two transactions dropping the same addresses never deadlock.
    connection
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO asset_let_go (address) \
             SELECT address FROM unnest($1::bytea[]) AS address ORDER BY address \
             ON CONFLICT (address) DO NOTHING",
            [address::array(addresses)],
        ))
        .await
        .map_err(PORT.failing("recording the addresses an asset let go"))?;
    Ok(())
}

/// The addresses the rows of `asset` that `delete` removes named.
async fn cleared(
    transaction: &DatabaseTransaction,
    delete: &str,
    asset: &Value,
) -> Result<BTreeSet<ContentAddress>, StoreError> {
    let failed = PORT.failing("clearing an asset's references");
    transaction
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            delete,
            [asset.clone()],
        ))
        .await
        .map_err(&failed)?
        .iter()
        .map(|row| row.try_get("", "address").map_err(&failed))
        .collect()
}

/// The replay `op` is answered with, if its manifest has already been applied.
///
/// The whole idempotency store: a replay needs the number the first application minted, and
/// everything else in the response is derivable from the manifest itself. Called **twice** by
/// [`apply_in`] — once before the row lock and once after — and the second call is the one that
/// is load-bearing; see the comment there.
async fn applied_sequence(
    transaction: &DatabaseTransaction,
    op: &LifecycleOp,
) -> Result<Option<OpOutcome>, StoreError> {
    let found = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT sync_seq, album_seq FROM applied_manifests WHERE manifest_hash = $1",
            [Value::from(op.manifest_hash.as_bytes().to_vec())],
        ))
        .await
        .map_err(PORT.failing("checking whether a manifest was already applied"))?;
    let Some(found) = found else { return Ok(None) };
    let sync_seq: i64 = found
        .try_get("", "sync_seq")
        .map_err(PORT.failing("reading a replayed sequence number"))?;
    tracing::info!(
        asset = %op.asset_id,
        action = op.action.as_str(),
        "a lifecycle write was replayed; nothing was written"
    );
    let album_seq: i64 = found
        .try_get("", "album_seq")
        .map_err(PORT.failing("reading a replayed album sequence number"))?;
    Ok(Some(OpOutcome::Replayed {
        sync_seq: sequence_from(sync_seq)?,
        album_seq: sequence_from(album_seq)?,
    }))
}

/// Begin a transaction, or say why not.
async fn begin(connection: &DatabaseConnection) -> Result<DatabaseTransaction, StoreError> {
    connection
        .begin()
        .await
        .map_err(PORT.failing("opening a transaction"))
}

/// Begin a read-only transaction whose statements all see **one** snapshot.
///
/// Every read here answers from more than one statement: an asset row, then its blobs, then the
/// manifests its chain has moved past. Under PostgreSQL's default `READ COMMITTED` each of those
/// takes a *fresh* snapshot, so a concurrent finalization landing between them yields a row
/// nobody ever held — the clearest case being
/// [`AssetIndex::find_references`], where `state` and `hold`
/// decide whether bytes are served and `role` and `original_held` come from the blob rows. A
/// takedown applied between the two statements would produce a reference that says "no hold"
/// about an asset that has one.
///
/// `REPEATABLE READ` is what actually fixes that; wrapping the statements in a default
/// transaction would look like a fix and change nothing. `ReadOnly` is not decoration either —
/// it makes "this path does not write" a property the database enforces rather than one the
/// reader has to confirm by reading every statement.
async fn begin_read_snapshot(
    connection: &DatabaseConnection,
) -> Result<DatabaseTransaction, StoreError> {
    connection
        .begin_with_config(
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        )
        .await
        .map_err(PORT.failing("opening a read snapshot"))
}

/// Commit, or say why not.
async fn commit(transaction: DatabaseTransaction) -> Result<(), StoreError> {
    transaction
        .commit()
        .await
        .map_err(PORT.failing("committing a transaction"))
}

// -------------------------------------------------------------------------------------------
// The two finalization writes, inside a caller's transaction
//
// Each is the whole decision and write of its operation, and neither begins or commits: the
// caller does, which is what lets a finalization append its custody receipt to the same
// transaction before committing (#693).
// -------------------------------------------------------------------------------------------

/// Decide `authority` inside `transaction`, holding the facts it was decided on still until the
/// transaction ends ([`super::authority`] fixes the order).
///
/// Taken before the asset row is locked. Each read is a statement of its own, so under
/// `READ COMMITTED` it sees whatever the writer it waited for committed.
async fn authority_held(
    transaction: &DatabaseTransaction,
    authority: &WritePrecondition,
) -> Result<Result<(), AuthorityFault>, StoreError> {
    let directory =
        crate::directory::postgres::fetch_held(transaction, &authority.uploader).await?;
    let album = crate::album::postgres::read_held(transaction, &authority.album).await?;
    let membership = crate::membership::postgres::membership_held(
        transaction,
        &authority.album,
        &authority.uploader,
    )
    .await?;
    Ok(authority.judge(album.as_ref(), &membership, directory.as_ref()))
}

/// [`AssetIndex::record_blob`]'s decision and write, inside `transaction`.
async fn record_in(
    transaction: &DatabaseTransaction,
    asset: &AssetId,
    blob: BlobRecord,
    authority: Result<(), AuthorityFault>,
) -> Result<BlobOutcome, StoreError> {
    let Some(row) = hydrate_locked(transaction, asset).await? else {
        return Ok(BlobOutcome::NotFound);
    };

    if row
        .blobs
        .iter()
        .any(|held| held.role == blob.role && held.address == blob.address)
    {
        // A retried finalization. Idempotent by address rather than by role, so a genuine
        // retry is free.
        return Ok(BlobOutcome::AlreadyHeld(Box::new(row)));
    }
    if let Err(fault) = authority {
        return Ok(BlobOutcome::Unauthorized(fault));
    }
    if is_singular(blob.role) && row.blobs.iter().any(|held| held.role == blob.role) {
        // Refused rather than overwritten: an upload that re-pointed a singular role would swap
        // bytes under a signature that still verifies against the old ones.
        return Ok(BlobOutcome::Conflict);
    }
    if let Some(role) = super::unnamed_role(&row, &blob) {
        return Ok(BlobOutcome::NotNamed(role));
    }
    // Invariant 18 for a create: the manifest landing here publishes its epoch, so it is checked
    // against the album's high-water mark in the critical section `apply_op` reads it in.
    if let Some(submitted) = create_epoch(&row, &blob) {
        let stored = album_epoch_locked(transaction, &row.album_id).await?;
        if submitted < stored {
            tracing::info!(
                %asset,
                stored,
                submitted,
                "a create was refused: its manifest's album epoch regresses"
            );
            return Ok(BlobOutcome::AmkRegressed { stored });
        }
    }

    let mut row = row;
    row.blobs.push(BlobRef {
        role: blob.role,
        address: blob.address,
        size: blob.size,
    });
    row.blobs.sort();
    // Through `stored`, because this row is returned to the caller without being read back: a
    // `BIGINT` of microseconds cannot carry the nanoseconds `Timestamp` does, so the untruncated
    // value would differ from what the next `read` produces.
    row.updated_at = stored(blob.finalized_at);

    // The create's provenance blob is the asset's first accepted manifest, so it is the chain
    // the first lifecycle op must name (invariant 17). Set from the record's own
    // `manifest_sha256` and never from the content address. The manifest's album-key
    // epoch lands with it: invariant 18 reads the album's high-water mark off the rows.
    if blob.role == BlobRole::Provenance
        && row.chain_head.is_none()
        && let Some(manifest_sha256) = blob.manifest_sha256
    {
        row.chain_head = Some(manifest_sha256);
        row.named = blob.named;
        if let Some(amk_version) = blob.amk_version {
            row.amk_version = amk_version;
        }
    }

    let minted = if row.state == AssetState::Tombstoned {
        // A late blob for a deleted asset is stored — the bytes exist and GC must see the
        // reference — but publishes nothing.
        None
    } else if row.is_publishable() {
        let minted = mint(transaction, &row).await?;
        row.state = AssetState::Visible;
        row.publish_at(minted);
        Some(minted.owner)
    } else {
        None
    };

    persist(transaction, &row).await?;
    Ok(BlobOutcome::Recorded {
        row: Box::new(row),
        minted,
    })
}

/// Say so when a committed `record_blob` published its asset.
fn log_publication(asset: &AssetId, outcome: &BlobOutcome) {
    if let BlobOutcome::Recorded {
        minted: Some(seq), ..
    } = outcome
    {
        tracing::info!(%asset, sync_seq = seq, "an asset became visible on its owner's feed");
    }
}

/// Say so when a lifecycle write committed.
fn log_application(op: &LifecycleOp, sync_seq: u64) {
    tracing::info!(
        asset = %op.asset_id,
        action = op.action.as_str(),
        sync_seq,
        "a lifecycle write was applied"
    );
}

/// Take `album`'s index lock for the rest of the transaction: what its epoch is read under and
/// its sequence minted under.
async fn lock_album(transaction: &DatabaseTransaction, album: &AlbumId) -> Result<(), StoreError> {
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtext('asset_index_album:' || $1))",
            [Value::from(album.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("locking an album's index"))?;
    Ok(())
}

/// The album's invariant-18 high-water mark, read inside the album's critical section.
///
/// **Serialized per album before the mark is read.** The caller's row lock covers one asset
/// only, and at `READ COMMITTED` the `MAX` below would otherwise see nothing a concurrent write
/// on a *sibling* asset has not yet committed: an epoch-1 write and an epoch-2 write would both
/// read the old mark, both pass, and the epoch-1 write could mint — and reach the feed — after
/// the epoch-2 one. A transaction-scoped advisory lock on the album makes the read, the decision
/// and the write one critical section per album, which is what the in-memory double's single
/// mutex gives it. Both writes that publish an epoch take it — a lifecycle op and a create's
/// manifest landing — so they are ordered against each other as well as among themselves.
///
/// The key is prefixed so it cannot share `membership`'s lock on the same album id; a 32-bit
/// `hashtext` collision costs serialization, never correctness, as `membership/postgres.rs` sets
/// out. Each transaction takes exactly one such lock, always after its one asset-row lock and
/// before any counter row, so two writers cannot wait on each other.
async fn album_epoch_locked(
    transaction: &DatabaseTransaction,
    album: &AlbumId,
) -> Result<u64, StoreError> {
    lock_album(transaction, album).await?;
    let epoch = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT COALESCE(MAX(amk_version), 0) AS stored FROM assets WHERE album_id = $1",
            [Value::from(album.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("reading an album's epoch"))?
        .ok_or_else(|| StoreError::Rejected {
            store: PORT.store,
            detail: "the album epoch query returned no row".to_owned(),
        })?;
    let column: i64 = epoch
        .try_get("", "stored")
        .map_err(PORT.failing("reading an album's epoch"))?;
    sequence_from(column)
}

/// [`AssetIndex::apply_op`]'s decision and write, inside `transaction`.
///
/// Only [`OpOutcome::Applied`] leaves anything in the transaction worth committing. Every
/// other outcome is to be answered with the transaction rolled back: a `Replayed` reached
/// through the `applied_manifests` conflict has minted a number that must not survive.
async fn apply_in(
    transaction: &DatabaseTransaction,
    op: &LifecycleOp,
    authority: Result<(), AuthorityFault>,
) -> Result<OpOutcome, StoreError> {
    // Idempotency first, before any invariant: a byte-identical resubmission of an
    // already-applied op is not a stale chain, it is the same op arriving twice. Checking 17
    // first would answer `409` to a client whose only fault was losing an acknowledgement.
    if let Some(replayed) = applied_sequence(transaction, op).await? {
        return Ok(replayed);
    }

    let Some(row) = hydrate_locked(transaction, &op.asset_id).await? else {
        return Ok(OpOutcome::NotFound);
    };

    // **And again, now that the asset row is locked.** The first look is an optimisation — it
    // answers a leisurely retry without taking a lock — and on its own it is a
    // read-then-decide with a window in it: two identical submissions racing both find
    // nothing, and the loser then serializes on `FOR UPDATE` behind a winner that has meanwhile
    // inserted the very row it looked for. Answering that loser from the state it read before
    // the lock produces the wrong outcome twice over — it would fail invariant 17 against a
    // chain head the winner has just advanced, and report `StaleChain` to a client whose
    // manifest *was* applied, by the winner, moments ago.
    //
    // The retry inside the critical section is what makes `Replayed` the answer either way,
    // which is what the port promises: a byte-identical resubmission has the same hash, so it
    // is the same op however it arrived. The row lock serializes two submissions **to this
    // asset**; the `applied_manifests` insert below covers the one race the lock cannot, the
    // same manifest hash arriving on a sibling asset.
    if let Some(replayed) = applied_sequence(transaction, op).await? {
        return Ok(replayed);
    }
    // Not this caller's asset, or not in the album the op was addressed to. Both are the same
    // answer, and neither is distinguishable from an asset that never existed.
    if row.owner_id != op.owner_id || row.album_id != op.album_id {
        tracing::info!(
            asset = %op.asset_id,
            "a lifecycle write was refused: the asset is not this caller's"
        );
        return Ok(OpOutcome::NotFound);
    }
    if let Some(replayed) = chain_holds(&row, op) {
        return Ok(replayed);
    }
    // A row nothing can see yet has no chain to extend.
    if row.state == AssetState::Pending {
        return Ok(OpOutcome::NotFound);
    }

    if let Err(fault) = authority {
        return Ok(OpOutcome::Unauthorized(fault));
    }

    // Invariant 17, decided under the row lock rather than by the caller: a read-compare-write
    // above this port has a window in which two ops chain onto the same head, which is the
    // double-apply the invariant exists to catch.
    if !super::extends_chain(&row, op) {
        tracing::info!(
            asset = %op.asset_id,
            action = op.action.as_str(),
            "a lifecycle write was refused: it does not chain onto the stored head"
        );
        return Ok(OpOutcome::StaleChain {
            head: row.chain_head,
        });
    }

    // Invariant 18, over the **album's** high-water mark rather than this row's: an epoch is an
    // album-wide fact, so an op on a stale asset must not re-admit an epoch the album has
    // already moved past. Read under the album's lock, which `album_epoch_locked` explains.
    let album_epoch = album_epoch_locked(transaction, &op.album_id).await?;
    if op.amk_version < album_epoch {
        tracing::info!(
            asset = %op.asset_id,
            stored = album_epoch,
            submitted = op.amk_version,
            "a lifecycle write was refused: the album epoch regresses"
        );
        return Ok(OpOutcome::AmkRegressed {
            stored: album_epoch,
        });
    }

    // The retention window, under the same row lock the purge re-checks its own predicate
    // under: a restore and a purge of one tombstone serialize here, so a restore the window
    // admits never meets a purged row, and one it refuses writes nothing.
    if let Some(refusal) = super::restore_refusal(&row, op) {
        tracing::info!(
            asset = %op.asset_id,
            retention_until = ?row.retention_until,
            at = %op.at,
            "a trash-restore was refused: the retention window has closed"
        );
        return Ok(refusal);
    }

    let before = row.clone();
    let mut row = row;
    row.state = match op.action {
        OpAction::Delete => AssetState::Tombstoned,
        // A restore returns the asset to the live set. Every other action leaves the state
        // alone — re-uploading the bytes of something you deleted does not undelete it, because
        // undeleting is what a `trash-restore` is for.
        OpAction::TrashRestore => AssetState::Visible,
        OpAction::MetadataUpdate | OpAction::Derivative | OpAction::Replace => row.state,
    };
    // The provenance blob is re-pointed on every op: the chain *is* a succession of manifests,
    // so the newest one is what the feed must serve.
    set_singular(&mut row, BlobRole::Provenance, &op.provenance);
    super::release(&mut row, op);
    if let Some(metadata) = &op.metadata {
        set_singular(&mut row, BlobRole::Metadata, metadata);
    }
    // A replace's whole point: the authorized form of the change `record_blob`
    // refuses, arriving with a manifest that chains onto the one it supersedes.
    if let Some(original) = &op.original {
        set_singular(&mut row, BlobRole::Original, original);
    }
    super::rename(&mut row, op);
    row.chain_head = Some(op.manifest_hash);
    row.amk_version = op.amk_version;
    row.retention_until = match op.action {
        OpAction::Delete => super::retention::after_delete(&before, op).map(stored),
        // Back in the live set: there is no window left to run out.
        OpAction::TrashRestore => None,
        OpAction::MetadataUpdate | OpAction::Derivative | OpAction::Replace => row.retention_until,
    };
    row.updated_at = stored(op.at);

    let minted = mint(transaction, &row).await?;
    let sync_seq = minted.owner;
    row.move_to(minted);
    // `ON CONFLICT DO NOTHING` on the manifest hash (#523). The asset-row lock does not cover a
    // concurrent op carrying the same hash on a *sibling* asset: both pass the look-ups above,
    // and the loser's insert then waits on the winner's uncommitted row and, without this,
    // failed with a unique violation the route answered as `503`. Decided by the index instead,
    // the loser learns the hash is applied, and answers exactly as it would have had it arrived
    // a moment later — `Replayed` with the winner's number. The caller rolls this transaction
    // back, and with it the number it minted.
    let recorded = transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO applied_manifests (manifest_hash, sync_seq, album_seq, answered_until) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (manifest_hash) DO NOTHING",
            [
                Value::from(op.manifest_hash.as_bytes().to_vec()),
                Value::from(sync_seq as i64),
                Value::from(minted.album as i64),
                Value::from(to_micros(op.at.saturating_add(REPLAY_ROW).unwrap_or(op.at))),
            ],
        ))
        .await
        .map_err(PORT.failing("recording an applied manifest"))?;
    if recorded.rows_affected() == 0 {
        // `READ COMMITTED`: this statement's snapshot is fresh, so it sees the row the
        // conflicting insert waited on.
        let Some(replayed) = applied_sequence(transaction, op).await? else {
            return Err(StoreError::Rejected {
                store: PORT.store,
                detail: "a manifest hash conflicted with a row that could not then be read"
                    .to_owned(),
            });
        };
        return Ok(replayed);
    }
    persist(transaction, &row).await?;
    Ok(OpOutcome::Applied {
        row: Box::new(row),
        sync_seq,
    })
}

/// [`AssetIndex::restore`] and [`AssetIndex::restore_under`], one transaction.
async fn restore_row(
    connection: &DatabaseConnection,
    row: AssetRow,
    authority: Option<&WritePrecondition>,
) -> Result<RestoreOutcome, StoreError> {
    let transaction = begin(connection).await?;
    let verdict = match authority {
        Some(authority) => authority_held(&transaction, authority).await?,
        None => Ok(()),
    };
    if let Err(fault) = verdict {
        // A row that is already there is compared, never written, so it answers first.
        let existing = hydrate(&transaction, &row.asset_id).await?;
        return Ok(
            existing.map_or(RestoreOutcome::Unauthorized(fault), |existing| {
                RestoreOutcome::Present(Box::new(existing))
            }),
        );
    }
    // `ON CONFLICT DO NOTHING`: a row that exists is compared by the caller, never
    // overwritten, and the conflict is the check — a read-then-insert would race a
    // finalization of the same asset.
    let inserted = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO assets (asset_id, owner_id, album_id, protocol_version, \
             crypto_suite_id, state, amk_version, created_at, updated_at, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (asset_id) DO NOTHING RETURNING asset_id",
            [
                Value::from(row.asset_id.as_str().to_owned()),
                Value::from(row.owner_id.as_str().to_owned()),
                Value::from(row.album_id.as_str().to_owned()),
                Value::from(row.protocol_version.clone()),
                Value::from(i32::from(row.crypto_suite_id)),
                Value::from(state_token(row.state).to_owned()),
                Value::from(row.amk_version as i64),
                Value::from(to_micros(row.created_at)),
                Value::from(to_micros(row.updated_at)),
                Value::from(row.created_by.as_ref().map(|by| by.as_str().to_owned())),
            ],
        ))
        .await
        .map_err(PORT.failing("restoring an asset row"))?;
    if inserted.is_none() {
        let existing = hydrate(&transaction, &row.asset_id).await?;
        commit(transaction).await?;
        return existing
            .map(|existing| RestoreOutcome::Present(Box::new(existing)))
            .ok_or_else(|| StoreError::Rejected {
                store: PORT.store,
                detail: "an asset id conflicted with a row that could not then be read".to_owned(),
            });
    }
    // An unprovable row is numbered by the owner's allocator inside this transaction, the
    // same counter row every publication mints from, so a live server cannot hand the
    // same number to another write.
    let mut row = row;
    if row.state != AssetState::Pending || row.sync_seq.is_some() {
        lock_album(&transaction, &row.album_id).await?;
        let album = Counter::Album(&row.owner_id, &row.album_id);
        if let Some(seq) = row.album_seq {
            raise(&transaction, album, seq).await?;
        } else {
            row.album_seq = Some(next_of(&transaction, album).await?);
            row.album_first_seq = row.album_seq;
        }
        let owner = Counter::Owner(&row.owner_id);
        if let Some(seq) = row.sync_seq {
            raise(&transaction, owner, seq).await?;
        } else {
            row.sync_seq = Some(next_of(&transaction, owner).await?);
            row.first_seq = row.sync_seq;
        }
    }
    // The remaining columns and the collections, through the one writer every mutation here uses.
    persist(&transaction, &row).await?;
    commit(transaction).await?;
    tracing::debug!(asset = %row.asset_id, sync_seq = ?row.sync_seq, "restored a rebuilt row");
    Ok(RestoreOutcome::Restored)
}

/// Put `asset` under `hold`, or lift the one it is under, through `connection`: a pool, or the
/// transaction that also records why.
pub(crate) async fn set_hold_through<C: ConnectionTrait>(
    connection: &C,
    asset: &AssetId,
    hold: Option<ServingHold>,
) -> Result<HoldOutcome, StoreError> {
    // `IS DISTINCT FROM` rather than `<>` so a null-to-null no-op is `Unchanged` rather
    // than an update nobody can see: re-applying a takedown must not append a second
    // provenance record claiming the asset was taken down twice.
    let applied = connection
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE assets SET hold = $2 WHERE asset_id = $1 AND hold IS DISTINCT FROM $2",
            [
                Value::from(asset.as_str().to_owned()),
                Value::from(hold.map(|hold| hold.as_str().to_owned())),
            ],
        ))
        .await
        .map_err(PORT.failing("placing a serving hold"))?;
    if applied.rows_affected() == 1 {
        if let Some(hold) = hold {
            tracing::info!(
                %asset,
                hold = hold.as_str(),
                "an asset was placed under a serving hold; its bytes are untouched"
            );
        } else {
            tracing::info!(%asset, "an asset's serving hold was lifted");
        }
        return Ok(HoldOutcome::Applied);
    }

    let exists = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT 1 AS present FROM assets WHERE asset_id = $1",
            [Value::from(asset.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing("reading an asset row"))?;
    Ok(if exists.is_some() {
        HoldOutcome::Unchanged
    } else {
        HoldOutcome::NotFound
    })
}

impl AssetIndex for PostgresAssetIndex {
    fn reserve(&self, asset: PendingAsset) -> IndexFuture<'_, Reservation> {
        Box::pin(async move {
            // `ON CONFLICT DO NOTHING` rather than a read followed by a write: two sessions of
            // one bundle reserve unconditionally at creation, so this is the *normal* path and
            // a read-then-write would let both believe they created the row.
            //
            // **`RETURNING`, and one transaction around the whole thing.** The row a
            // `Reservation::Created` carries is the row the `INSERT` wrote, read out of the
            // statement that wrote it — so it cannot be a *later* state of that asset that a
            // concurrent finalization has already moved on. Reading it back separately would
            // make `Created` mean "created, and here is whatever it looks like now", which is a
            // different and weaker claim; the conformance suite asserts
            // `created.state == Pending` and `created.sync_seq.is_none()`, and both of those are
            // properties of the moment of creation rather than of the present.
            let transaction = begin(&self.connection).await?;
            let created = transaction
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "INSERT INTO assets (asset_id, owner_id, album_id, protocol_version, \
                         crypto_suite_id, state, amk_version, created_at, updated_at, created_by) \
                         VALUES ($1, $2, $3, $4, $5, 'pending', 0, $6, $6, $7) \
                         ON CONFLICT (asset_id) DO NOTHING \
                         RETURNING {ASSET_COLUMNS}"
                    ),
                    [
                        Value::from(asset.asset_id.as_str().to_owned()),
                        Value::from(asset.owner_id.as_str().to_owned()),
                        Value::from(asset.album_id.as_str().to_owned()),
                        Value::from(asset.protocol_version.clone()),
                        Value::from(i32::from(asset.crypto_suite_id)),
                        Value::from(to_micros(asset.created_at)),
                        Value::from(asset.created_by.as_str().to_owned()),
                    ],
                ))
                .await
                .map_err(PORT.failing("reserving an asset row"))?;

            if let Some(created) = created {
                // A row that has just been inserted holds no blobs and no superseded manifests,
                // by construction — so there is nothing to load, and querying for it would be a
                // round trip to be told what the `INSERT` already fixed.
                let row = asset_without_collections(&created)?;
                commit(transaction).await?;
                tracing::debug!(asset = %asset.asset_id, "reserved a pending asset row");
                return Ok(Reservation::Created(Box::new(row)));
            }

            // The insert conflicted, so a row exists. Read it inside the same transaction, so
            // the row this compares against is the row it returns.
            let existing = hydrate(&transaction, &asset.asset_id).await?;
            commit(transaction).await?;
            let Some(existing) = existing else {
                // Kept as a defensive refusal rather than deleted, and it is worth saying which:
                // nothing in this crate removes an `assets` row — `purge` clears a row's blob
                // references and keeps the tombstone deliberately — so an insert that conflicted
                // against a row a `SELECT` in the same transaction cannot then see is a database
                // this server does not understand. `Rejected` says whether state changed is
                // unknown, which is exactly right, and it beats an `expect` in a path a client
                // can reach.
                return Err(StoreError::Rejected {
                    store: PORT.store,
                    detail: "an asset id conflicted with a row that could not then be read"
                        .to_owned(),
                });
            };

            let agrees = existing.owner_id == asset.owner_id
                && existing.album_id == asset.album_id
                && existing.protocol_version == asset.protocol_version
                && existing.crypto_suite_id == asset.crypto_suite_id;
            Ok(if agrees {
                Reservation::Joined(Box::new(existing))
            } else {
                // Carries nothing: the caller is by definition not the party the row belongs
                // to, and the asset id is client-chosen.
                Reservation::Conflict
            })
        })
    }

    fn read<'a>(&'a self, asset: &'a AssetId) -> IndexFuture<'a, Option<AssetRow>> {
        Box::pin(async move {
            // One snapshot: the row, its blobs and its superseded chain are one fact, and three
            // statements at `READ COMMITTED` can return three different moments of it.
            let snapshot = begin_read_snapshot(&self.connection).await?;
            let row = hydrate(&snapshot, asset).await?;
            commit(snapshot).await?;
            Ok(row)
        })
    }

    fn record_blob<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
    ) -> IndexFuture<'a, BlobOutcome> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let outcome = record_in(&transaction, asset, blob, Ok(())).await?;
            // Committed whatever the outcome: a refusal wrote nothing, so its commit is the
            // release of the row lock and nothing more.
            commit(transaction).await?;
            log_publication(asset, &outcome);
            Ok(outcome)
        })
    }

    fn record_blob_with_receipt<'a>(
        &'a self,
        asset: &'a AssetId,
        blob: BlobRecord,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<BlobOutcome>> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let authority = authority_held(&transaction, custody.authority).await?;
            let outcome = record_in(&transaction, asset, blob, authority).await?;
            if !outcome.holds_the_blob() {
                // Nothing was written; dropping the transaction rolls back nothing but a lock.
                return Ok(Receipted {
                    outcome,
                    receipt: None,
                });
            }
            // The receipt in the transaction that wrote the rows (#693): an error here drops
            // the transaction, so the rows are rolled back with it and neither is committed.
            let receipt = attestation::postgres::issue_in(
                &transaction,
                custody.draft.clone(),
                custody.signer,
            )
            .await?;
            commit(transaction).await?;
            log_publication(asset, &outcome);
            tracing::info!(
                %asset,
                upload_id = %custody.draft.upload_id,
                receipt_seq = receipt.as_ref().map(|receipt| receipt.core.receipt_seq),
                "recorded a blob and its custody receipt in one transaction"
            );
            Ok(Receipted { outcome, receipt })
        })
    }

    fn tombstone<'a>(
        &'a self,
        asset: &'a AssetId,
        at: Timestamp,
    ) -> IndexFuture<'a, Option<AssetRow>> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let Some(mut row) = hydrate_locked(&transaction, asset).await? else {
                return Ok(None);
            };
            if row.state == AssetState::Tombstoned {
                return Ok(Some(row));
            }

            // A row nobody could see needs no retraction, so it takes no sequence number. It
            // still becomes terminal, so its id cannot be reserved back into life.
            let was_published = row.sync_seq.is_some();
            row.state = AssetState::Tombstoned;
            row.updated_at = stored(at);
            if was_published {
                let minted = mint(&transaction, &row).await?;
                row.move_to(minted);
            }
            persist(&transaction, &row).await?;
            commit(transaction).await?;
            tracing::info!(%asset, published = was_published, "an asset was tombstoned");
            Ok(Some(row))
        })
    }

    fn find_by_address<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Option<AssetId>> {
        Box::pin(async move {
            // Both scopes are load-bearing and for different reasons — owner is the disclosure
            // boundary, album is the merge contract. Ordered by asset id so the answer does not
            // depend on physical row order.
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT a.asset_id FROM assets a \
                     JOIN asset_blobs b ON b.asset_id = a.asset_id \
                     WHERE a.owner_id = $1 AND a.album_id = $2 AND b.address = $3 \
                       AND a.state <> 'tombstoned' \
                     ORDER BY a.asset_id COLLATE \"C\" LIMIT 1",
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(album.as_str().to_owned()),
                        Value::from(address),
                    ],
                ))
                .await
                .map_err(PORT.failing("looking an address up in an album"))?;
            let Some(found) = found else { return Ok(None) };
            let asset_id: String = found
                .try_get("", "asset_id")
                .map_err(PORT.failing("reading an asset id"))?;
            Ok(Some(AssetId::new(asset_id)))
        })
    }

    fn find_references<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> IndexFuture<'a, Vec<BlobReference>> {
        Box::pin(async move {
            // Every holder, **visible** ones first, then tombstoned ones, each in asset-id byte
            // order; a pending row is not a reference at all. Content addressing means two
            // assets share a thumbnail — across owners, too (#462) — so the serving path has
            // to see all of them to judge a caller against the one it is entitled through.
            //
            // All of it in **one statement**, which is one snapshot and one round trip however
            // many holders there are. This is the read the serving path decides a takedown from,
            // and `BlobReference`'s own docs say the decision has to come from the *same read*
            // that found the reference — "one round trip, and no window in which a hold applied
            // between the two reads is missed". The role and `original_held` are the only facts
            // the reference needs from `asset_blobs`, so they are subqueries here rather than a
            // per-holder `load_collections`: that cost one extra round trip per holder on every
            // fetch, for a list the fold usually stops reading at its first entry.
            let found = self
                .connection
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    FIND_REFERENCES_SQL,
                    [Value::from(address)],
                ))
                .await
                .map_err(PORT.failing("looking an address up for the serving path"))?;
            let column = PORT.failing("reading a blob reference");
            let mut references = Vec::with_capacity(found.len());
            for found in &found {
                let asset_id: String = found.try_get("", "asset_id").map_err(&column)?;
                let owner_id: String = found.try_get("", "owner_id").map_err(&column)?;
                let album_id: String = found.try_get("", "album_id").map_err(&column)?;
                let state: String = found.try_get("", "state").map_err(&column)?;
                let hold: Option<String> = found.try_get("", "hold").map_err(&column)?;
                let role: String = found.try_get("", "role").map_err(&column)?;
                let original_held: bool = found.try_get("", "original_held").map_err(&column)?;
                let retention_until: Option<i64> =
                    found.try_get("", "retention_until").map_err(&column)?;
                references.push(BlobReference {
                    asset_id: AssetId::new(asset_id),
                    album_id: AlbumId::new(album_id),
                    owner_id: OwnerId::new(owner_id),
                    role: role_from(&role)?,
                    state: state_from(&state)?,
                    original_held: crate::upload::visibility::derive_original_held(original_held),
                    hold: hold_from(hold)?,
                    retention_until: retention_until.map(instant_from).transpose()?,
                });
            }
            tracing::trace!(
                holders = references.len(),
                "read every holder of an address"
            );
            Ok(references)
        })
    }

    fn apply_op(&self, op: LifecycleOp) -> IndexFuture<'_, OpOutcome> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let outcome = apply_in(&transaction, &op, Ok(())).await?;
            // Only an application commits. Every other outcome is answered with the
            // transaction dropped, which rolls back whatever it holds — the number a conflicting
            // `applied_manifests` insert minted, in particular.
            if let OpOutcome::Applied { sync_seq, .. } = &outcome {
                commit(transaction).await?;
                log_application(&op, *sync_seq);
            }
            Ok(outcome)
        })
    }

    fn apply_op_under<'a>(
        &'a self,
        op: LifecycleOp,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, OpOutcome> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let held = authority_held(&transaction, authority).await?;
            let outcome = apply_in(&transaction, &op, held).await?;
            // Only an application commits, as `apply_op`.
            if let OpOutcome::Applied { sync_seq, .. } = &outcome {
                commit(transaction).await?;
                log_application(&op, *sync_seq);
            }
            Ok(outcome)
        })
    }

    fn issue_receipt<'a>(
        &'a self,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Result<Option<CustodyReceipt>, AuthorityFault>> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            if let Err(fault) = authority_held(&transaction, custody.authority).await? {
                return Ok(Err(fault));
            }
            let receipt = attestation::postgres::issue_in(
                &transaction,
                custody.draft.clone(),
                custody.signer,
            )
            .await?;
            commit(transaction).await?;
            Ok(Ok(receipt))
        })
    }

    fn apply_op_with_receipt<'a>(
        &'a self,
        op: LifecycleOp,
        custody: Custody<'a>,
    ) -> IndexFuture<'a, Receipted<OpOutcome>> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let authority = authority_held(&transaction, custody.authority).await?;
            let outcome = apply_in(&transaction, &op, authority).await?;
            let receipt = match &outcome {
                OpOutcome::Applied { sync_seq, .. } => {
                    // The receipt in the transaction that applied the op (#693): an error here
                    // drops the transaction, and the op is rolled back with it.
                    let receipt = attestation::postgres::issue_in(
                        &transaction,
                        custody.draft.clone(),
                        custody.signer,
                    )
                    .await?;
                    commit(transaction).await?;
                    log_application(&op, *sync_seq);
                    receipt
                }
                OpOutcome::Replayed { .. } => {
                    // The op committed in an earlier transaction, so there is nothing of this
                    // one's to keep: it is rolled back, and the receipt — the retry's, or the
                    // one an earlier attempt already holds — commits alone.
                    drop(transaction);
                    let receipt = begin(&self.connection).await?;
                    let issued = attestation::postgres::issue_in(
                        &receipt,
                        custody.draft.clone(),
                        custody.signer,
                    )
                    .await?;
                    commit(receipt).await?;
                    issued
                }
                OpOutcome::StaleChain { .. }
                | OpOutcome::AmkRegressed { .. }
                | OpOutcome::RetentionElapsed { .. }
                | OpOutcome::Unauthorized(_)
                | OpOutcome::NotFound => None,
            };
            Ok(Receipted { outcome, receipt })
        })
    }

    fn set_hold<'a>(
        &'a self,
        asset: &'a AssetId,
        hold: Option<ServingHold>,
    ) -> IndexFuture<'a, HoldOutcome> {
        Box::pin(set_hold_through(&self.connection, asset, hold))
    }

    fn repair_blob_size<'a>(
        &'a self,
        asset: &'a AssetId,
        role: BlobRole,
        address: &'a ContentAddress,
        size: u64,
    ) -> IndexFuture<'a, SizeRepair> {
        Box::pin(async move {
            // Under the asset row's `FOR UPDATE`, like every other writer: `persist` rewrites a
            // row's whole blob set, so an unlocked `UPDATE` here would be overwritten — size 0
            // and all — by an op that hydrated the row before it and committed after it, while
            // this pass reported the reference repaired.
            let transaction = begin(&self.connection).await?;
            let Some(mut row) = hydrate_locked(&transaction, asset).await? else {
                return Ok(SizeRepair::NotFound);
            };
            // The guard is re-checked on the locked row: a reference a live op re-pointed
            // between the pass's listing and this write no longer matches.
            let Some(blob) = row.blobs.iter_mut().find(|blob| {
                size > 0 && blob.size == 0 && blob.role == role && &blob.address == address
            }) else {
                return Ok(SizeRepair::Unchanged);
            };
            blob.size = size;
            // A published row moves to the feed's head, so a device that already synced it at
            // size 0 is sent it again at its real size. An unpublished row has no position.
            if row.sync_seq.is_some() {
                let minted = mint(&transaction, &row).await?;
                row.move_to(minted);
            }
            persist(&transaction, &row).await?;
            commit(transaction).await?;
            tracing::info!(
                %asset, role = role.as_str(), %address, size, sync_seq = row.sync_seq,
                "a blob reference recorded at size 0 now carries its size"
            );
            Ok(SizeRepair::Repaired)
        })
    }

    fn record_loss<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, LossRecord> {
        Box::pin(async move {
            if self.reference_count(address).await? == 0 {
                return Ok(LossRecord::Unreferenced);
            }
            let transaction = begin(&self.connection).await?;
            let recorded = transaction
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO lost_blobs AS held (address, found_at) VALUES ($1, $2) \
                     ON CONFLICT (address) DO UPDATE \
                       SET found_at = excluded.found_at, repaired_at = NULL \
                       WHERE held.repaired_at IS NOT NULL",
                    [Value::from(address), Value::from(to_micros(at))],
                ))
                .await
                .map_err(PORT.failing("recording a lost blob"))?;
            if recorded.rows_affected() == 0 {
                return Ok(LossRecord::Known);
            }
            let entries = publish_again(&transaction, address).await?;
            commit(transaction).await?;
            Ok(LossRecord::Recorded { entries })
        })
    }

    fn record_repair<'a>(
        &'a self,
        address: &'a ContentAddress,
        at: Timestamp,
    ) -> IndexFuture<'a, bool> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let repaired = transaction
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE lost_blobs SET repaired_at = $2 \
                     WHERE address = $1 AND repaired_at IS NULL",
                    [Value::from(address), Value::from(to_micros(at))],
                ))
                .await
                .map_err(PORT.failing("recording a repaired blob"))?;
            if repaired.rows_affected() == 0 {
                return Ok(false);
            }
            publish_again(&transaction, address).await?;
            commit(transaction).await?;
            Ok(true)
        })
    }

    fn forget_loss<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool> {
        Box::pin(async move {
            let forgotten = self
                .connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "DELETE FROM lost_blobs WHERE address = $1",
                    [Value::from(address)],
                ))
                .await
                .map_err(PORT.failing("forgetting a lost blob"))?;
            Ok(forgotten.rows_affected() > 0)
        })
    }

    fn losses(&self) -> IndexFuture<'_, Vec<Loss>> {
        Box::pin(async move {
            let failed = PORT.failing("reading the lost blobs");
            self.connection
                .query_all_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT address, found_at, repaired_at FROM lost_blobs \
                     ORDER BY address",
                ))
                .await
                .map_err(&failed)?
                .iter()
                .map(|row| {
                    let address: ContentAddress = row.try_get("", "address").map_err(&failed)?;
                    let found_at: i64 = row.try_get("", "found_at").map_err(&failed)?;
                    let repaired_at: Option<i64> =
                        row.try_get("", "repaired_at").map_err(&failed)?;
                    Ok(Loss {
                        address,
                        found_at: instant_from(found_at)?,
                        repaired_at: repaired_at.map(instant_from).transpose()?,
                    })
                })
                .collect()
        })
    }

    fn reference_count<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            // A **query**, never a stored counter. A manifest the chain has moved past is still
            // referenced; without that the collector reclaims the server's own
            // rebuttal evidence.
            let counted = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT COUNT(*) AS held FROM assets a WHERE \
                       EXISTS (SELECT 1 FROM asset_blobs b \
                               WHERE b.asset_id = a.asset_id AND b.address = $1) \
                       OR EXISTS (SELECT 1 FROM asset_superseded s \
                                  WHERE s.asset_id = a.asset_id AND s.address = $1)",
                    [Value::from(address)],
                ))
                .await
                .map_err(PORT.failing("counting the rows that name an address"))?
                .ok_or_else(|| StoreError::Rejected {
                    store: PORT.store,
                    detail: "the reference count returned no row".to_owned(),
                })?;
            let held: i64 = counted
                .try_get("", "held")
                .map_err(PORT.failing("reading a reference count"))?;
            sequence_from(held)
        })
    }

    fn let_go<'a>(&'a self, address: &'a ContentAddress) -> IndexFuture<'a, bool> {
        Box::pin(async move {
            let failed = PORT.failing("asking whether an asset let an address go");
            self.connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT EXISTS (SELECT 1 FROM asset_let_go WHERE address = $1) AS let_go",
                    [Value::from(address)],
                ))
                .await
                .map_err(&failed)?
                .ok_or_else(|| PORT.undecodable("an EXISTS query returned no row".to_owned()))?
                .try_get("", "let_go")
                .map_err(&failed)
        })
    }

    fn record_let_go<'a>(&'a self, addresses: &'a BTreeSet<ContentAddress>) -> IndexFuture<'a, ()> {
        Box::pin(remember_let_go(&self.connection, addresses))
    }

    fn rows<'a>(
        &'a self,
        after: Option<&'a AssetId>,
        limit: usize,
    ) -> IndexFuture<'a, Vec<AssetRow>> {
        Box::pin(async move {
            // Every row, whatever its state: a scrub that skipped pending or tombstoned rows
            // would skip exactly the rows a half-finished write leaves behind.
            //
            // `COLLATE "C"` is byte order, which is the in-memory adapter's `BTreeMap` order —
            // so "asset-id order" means one thing for both adapters rather than whatever the
            // database was initialised with. A locale collation would also be *self*-consistent
            // here (the cursor comparison and the ordering share it), so this is about adapter
            // parity rather than about a resumable walk: en_US.utf8 ignores punctuation at the
            // primary level, and asset ids are client-chosen and full of hyphens.
            let statement = match after {
                Some(after) => Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT {ASSET_COLUMNS} FROM assets \
                         WHERE asset_id COLLATE \"C\" > $1 \
                         ORDER BY asset_id COLLATE \"C\" LIMIT $2"
                    ),
                    [
                        Value::from(after.as_str().to_owned()),
                        Value::from(limit as i64),
                    ],
                ),
                None => Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT {ASSET_COLUMNS} FROM assets ORDER BY asset_id COLLATE \"C\" \
                         LIMIT $1"
                    ),
                    [Value::from(limit as i64)],
                ),
            };
            // One snapshot across the page and every row's collections: a scrub comparing the
            // index against the blob store must not be handed a row whose blob list came from a
            // later moment than its state.
            let snapshot = begin_read_snapshot(&self.connection).await?;
            let found = snapshot
                .query_all_raw(statement)
                .await
                .map_err(PORT.failing("walking the asset rows"))?;
            let mut rows = found
                .iter()
                .map(asset_without_collections)
                .collect::<Result<Vec<_>, _>>()?;
            load_all_collections(&snapshot, &mut rows).await?;
            commit(snapshot).await?;
            Ok(rows)
        })
    }

    fn tombstoned(&self, limit: usize) -> IndexFuture<'_, Vec<AssetRow>> {
        Box::pin(async move {
            // Oldest change first, so a bounded pass makes progress on the oldest deletions
            // rather than revisiting the same page. The asset id breaks ties so the order is
            // total and a resumed pass is deterministic. A tombstone a purge already emptied
            // holds no reference and is not listed (see the port's docs).
            let snapshot = begin_read_snapshot(&self.connection).await?;
            let found = snapshot
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT {ASSET_COLUMNS} FROM assets a WHERE a.state = 'tombstoned' \
                         AND (EXISTS (SELECT 1 FROM asset_blobs b WHERE b.asset_id = a.asset_id) \
                              OR EXISTS (SELECT 1 FROM asset_superseded s \
                                         WHERE s.asset_id = a.asset_id)) \
                         ORDER BY a.updated_at, a.asset_id COLLATE \"C\" LIMIT $1"
                    ),
                    [Value::from(limit as i64)],
                ))
                .await
                .map_err(PORT.failing("listing tombstoned rows"))?;
            let mut rows = found
                .iter()
                .map(asset_without_collections)
                .collect::<Result<Vec<_>, _>>()?;
            load_all_collections(&snapshot, &mut rows).await?;
            commit(snapshot).await?;
            Ok(rows)
        })
    }

    fn purge<'a>(&'a self, asset: &'a AssetId, now: Timestamp) -> IndexFuture<'a, PurgeOutcome> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let Some(mut row) = hydrate_locked(&transaction, asset).await? else {
                return Ok(PurgeOutcome::Unknown);
            };
            // Re-checked under `FOR UPDATE`: the caller's listing came from an earlier snapshot,
            // and a restore committed since then must keep its bytes.
            if let Some(refusal) = super::purge_refusal(&row, now) {
                tracing::info!(%asset, state = ?row.state, ?refusal, "a purge skipped a row that is no longer purgeable");
                return Ok(refusal);
            }
            // The row **stays**. A client that has not synced since the delete still has to
            // learn about it, so removing the row would make the deletion invisible rather than
            // final. The chain goes with the bytes it describes: a purge is the end of the
            // retention window the user's own signed delete fixed.
            row.blobs.clear();
            row.superseded.clear();
            persist(&transaction, &row).await?;
            commit(transaction).await?;
            tracing::info!(%asset, "purged a tombstoned asset's blob references");
            Ok(PurgeOutcome::Purged(Box::new(row)))
        })
    }

    fn feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>> {
        Box::pin(async move {
            // One snapshot: a page whose entries carried blob lists from different moments
            // would hand a client a manifest address and a metadata address that never coexisted.
            let snapshot = begin_read_snapshot(&self.connection).await?;
            let found = snapshot
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT {ASSET_COLUMNS} FROM assets \
                         WHERE owner_id = $1 AND sync_seq > $2 \
                         ORDER BY sync_seq LIMIT $3"
                    ),
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(after as i64),
                        Value::from(limit as i64),
                    ],
                ))
                .await
                .map_err(PORT.failing("reading a feed page"))?;
            let mut rows = found
                .iter()
                .map(asset_without_collections)
                .collect::<Result<Vec<_>, _>>()?;
            load_all_collections(&snapshot, &mut rows).await?;
            let lost = lost_among(&snapshot, &rows).await?;
            commit(snapshot).await?;
            // `entry_for` is shared with the in-memory adapter so both render an entry
            // identically — the `ChangeKind` rule in particular is the kind of thing two
            // adapters drift on.
            Ok(rows
                .iter()
                .filter_map(|row| entry_for(row, after, Sequence::Owner, &lost))
                .collect())
        })
    }

    fn head_seq<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            // The allocator's own row: the highest number this owner has minted, which is what
            // lets a page report whether the client is caught up without asking for another
            // page that would come back empty.
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT next_seq FROM owner_sequences WHERE owner_id = $1",
                    [Value::from(owner.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing("reading an owner's head sequence number"))?;
            let Some(found) = found else { return Ok(0) };
            let next: i64 = found
                .try_get("", "next_seq")
                .map_err(PORT.failing("reading an owner's head sequence number"))?;
            sequence_from(next)
        })
    }

    fn sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT epoch FROM owner_sync_epochs WHERE owner_id = $1",
                    [Value::from(owner.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing("reading an owner's sync epoch"))?;
            let Some(found) = found else { return Ok(0) };
            let epoch: i64 = found
                .try_get("", "epoch")
                .map_err(PORT.failing("reading an owner's sync epoch"))?;
            sequence_from(epoch)
        })
    }

    fn bump_sync_epoch<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            // One upsert, so two concurrent bumps each move the epoch rather than both writing
            // the same next value.
            let bumped = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO owner_sync_epochs (owner_id, epoch) VALUES ($1, 1) \
                     ON CONFLICT (owner_id) DO UPDATE SET epoch = owner_sync_epochs.epoch + 1 \
                     RETURNING epoch",
                    [Value::from(owner.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing("bumping an owner's sync epoch"))?
                .ok_or_else(|| StoreError::Rejected {
                    store: PORT.store,
                    detail: "the sync epoch bump returned no row".to_owned(),
                })?;
            let epoch: i64 = bumped
                .try_get("", "epoch")
                .map_err(PORT.failing("reading a bumped sync epoch"))?;
            let epoch = sequence_from(epoch)?;
            tracing::info!(%owner, epoch, "an owner moved to a new sync epoch");
            Ok(epoch)
        })
    }

    fn ledger_head<'a>(&'a self, owner: &'a OwnerId) -> IndexFuture<'a, Option<LedgerHead>> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT ledger_seq, ledger_hash FROM owner_ledger_heads WHERE owner_id = $1",
                    [Value::from(owner.as_str().to_owned())],
                ))
                .await
                .map_err(PORT.failing("reading an owner's ledger head"))?;
            let Some(found) = found else { return Ok(None) };
            let seq: i64 = found
                .try_get("", "ledger_seq")
                .map_err(PORT.failing("reading an owner's ledger head"))?;
            let hash: Vec<u8> = found
                .try_get("", "ledger_hash")
                .map_err(PORT.failing("reading an owner's ledger head"))?;
            let hash = hash_from(Some(hash))?
                .ok_or_else(|| PORT.undecodable("a stored ledger head has no hash".to_owned()))?;
            Ok(Some(LedgerHead {
                seq: sequence_from(seq)?,
                hash,
            }))
        })
    }

    fn anchored_owners(&self) -> IndexFuture<'_, Vec<OwnerId>> {
        Box::pin(async move {
            // `COLLATE "C"`: byte order, which is the order the in-memory adapter and the ledger's
            // own listing use.
            let found = self
                .connection
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT owner_id FROM owner_ledger_heads ORDER BY owner_id COLLATE \"C\"",
                    [],
                ))
                .await
                .map_err(PORT.failing("listing the owners with a ledger head"))?;
            let column = PORT.failing("reading an anchored owner");
            found
                .iter()
                .map(|row| {
                    row.try_get::<String>("", "owner_id")
                        .map(OwnerId::new)
                        .map_err(&column)
                })
                .collect()
        })
    }

    fn record_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: LedgerHead,
        recorded_at: Timestamp,
    ) -> IndexFuture<'a, ()> {
        Box::pin(async move {
            // One conditional upsert: the comparison and the write are one statement, so two
            // appends recording out of order cannot pull the head back.
            self.connection
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO owner_ledger_heads (owner_id, ledger_seq, ledger_hash, recorded_at) \
                     VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (owner_id) DO UPDATE \
                     SET ledger_seq = EXCLUDED.ledger_seq, ledger_hash = EXCLUDED.ledger_hash, \
                       recorded_at = GREATEST(owner_ledger_heads.recorded_at, EXCLUDED.recorded_at) \
                     WHERE owner_ledger_heads.ledger_seq < EXCLUDED.ledger_seq",
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(sequence_to(head.seq)?),
                        Value::from(head.hash.as_bytes().to_vec()),
                        Value::from(to_micros(recorded_at)),
                    ],
                ))
                .await
                .map_err(PORT.failing("recording an owner's ledger head"))?;
            Ok(())
        })
    }

    fn newest_recorded(&self) -> IndexFuture<'_, Option<Timestamp>> {
        Box::pin(async move {
            let doing = "reading the newest recorded instant";
            let newest: Option<i64> = self
                .connection
                .query_one_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT MAX(recorded_at) AS newest FROM owner_ledger_heads",
                ))
                .await
                .map_err(PORT.failing(doing))?
                .map(|row| row.try_get("", "newest"))
                .transpose()
                .map_err(PORT.failing(doing))?
                .flatten();
            if let Some(newest) = newest {
                return from_micros(newest)
                    .map(Some)
                    .ok_or_else(|| PORT.undecodable(format!("{newest}µs is not an instant")));
            }
            // No ledger has been appended to since this column was added, so the newest receipt
            // from before it stands in, unless an operator has said that one is wrong.
            let Some(newest) =
                crate::attestation::postgres::newest_received(&self.connection).await?
            else {
                return Ok(None);
            };
            let acknowledged = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT 1 AS found FROM clock_acknowledgements WHERE recorded_at = $1 LIMIT 1",
                    [Value::from(to_micros(newest))],
                ))
                .await
                .map_err(PORT.failing(doing))?;
            Ok(acknowledged.is_none().then_some(newest))
        })
    }

    fn acknowledge_recorded(&self, recorded: Timestamp, now: Timestamp) -> IndexFuture<'_, ()> {
        Box::pin(async move {
            let doing = "acknowledging a recorded instant";
            let transaction = self.connection.begin().await.map_err(PORT.failing(doing))?;
            for (sql, values) in [
                (
                    "INSERT INTO clock_acknowledgements (recorded_at, acknowledged_at) \
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                    vec![to_micros(recorded), to_micros(now)],
                ),
                (
                    "UPDATE owner_ledger_heads SET recorded_at = $1 WHERE recorded_at > $1",
                    vec![to_micros(now)],
                ),
            ] {
                transaction
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        sql,
                        values.into_iter().map(Value::from),
                    ))
                    .await
                    .map_err(PORT.failing(doing))?;
            }
            transaction.commit().await.map_err(PORT.failing(doing))?;
            tracing::info!(%recorded, %now, "acknowledged a recorded instant");
            Ok(())
        })
    }

    fn reset_ledger_head<'a>(
        &'a self,
        owner: &'a OwnerId,
        head: Option<LedgerHead>,
    ) -> IndexFuture<'a, ()> {
        Box::pin(async move {
            let statement = match head {
                Some(head) => Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO owner_ledger_heads (owner_id, ledger_seq, ledger_hash) \
                     VALUES ($1, $2, $3) \
                     ON CONFLICT (owner_id) DO UPDATE \
                     SET ledger_seq = EXCLUDED.ledger_seq, ledger_hash = EXCLUDED.ledger_hash",
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(sequence_to(head.seq)?),
                        Value::from(head.hash.as_bytes().to_vec()),
                    ],
                ),
                None => Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "DELETE FROM owner_ledger_heads WHERE owner_id = $1",
                    [Value::from(owner.as_str().to_owned())],
                ),
            };
            self.connection
                .execute_raw(statement)
                .await
                .map_err(PORT.failing("resetting an owner's ledger head"))?;
            tracing::info!(%owner, ledger_seq = ?head.map(|head| head.seq), "re-anchored an owner ledger");
            Ok(())
        })
    }

    fn restore(&self, row: AssetRow) -> IndexFuture<'_, RestoreOutcome> {
        Box::pin(async move { restore_row(&self.connection, row, None).await })
    }

    fn restore_under<'a>(
        &'a self,
        row: AssetRow,
        authority: &'a WritePrecondition,
    ) -> IndexFuture<'a, RestoreOutcome> {
        Box::pin(async move { restore_row(&self.connection, row, Some(authority)).await })
    }

    fn album_feed_page<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
        after: u64,
        limit: usize,
    ) -> IndexFuture<'a, Vec<FeedEntry>> {
        Box::pin(async move {
            // One snapshot, as the owner's page: see `feed_page`. Bound to the owner as well as
            // the album so the `(owner_id, album_id, album_seq)` index serves it.
            let snapshot = begin_read_snapshot(&self.connection).await?;
            let found = snapshot
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "SELECT {ASSET_COLUMNS} FROM assets \
                         WHERE owner_id = $1 AND album_id = $2 AND album_seq > $3 \
                         ORDER BY album_seq LIMIT $4"
                    ),
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(album.as_str().to_owned()),
                        Value::from(after as i64),
                        Value::from(limit as i64),
                    ],
                ))
                .await
                .map_err(PORT.failing("reading an album's feed page"))?;
            let mut rows = found
                .iter()
                .map(asset_without_collections)
                .collect::<Result<Vec<_>, _>>()?;
            load_all_collections(&snapshot, &mut rows).await?;
            let lost = lost_among(&snapshot, &rows).await?;
            commit(snapshot).await?;
            Ok(rows
                .iter()
                .filter_map(|row| entry_for(row, after, Sequence::Album, &lost))
                .collect())
        })
    }

    fn album_head_seq<'a>(
        &'a self,
        owner: &'a OwnerId,
        album: &'a AlbumId,
    ) -> IndexFuture<'a, u64> {
        Box::pin(async move {
            let found = self
                .connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT COALESCE(MAX(album_seq), 0)::bigint AS head FROM assets \
                     WHERE owner_id = $1 AND album_id = $2",
                    [
                        Value::from(owner.as_str().to_owned()),
                        Value::from(album.as_str().to_owned()),
                    ],
                ))
                .await
                .map_err(PORT.failing("reading an album's head sequence number"))?
                .ok_or_else(|| StoreError::Rejected {
                    store: PORT.store,
                    detail: "the album head query returned no row".to_owned(),
                })?;
            let head: i64 = found
                .try_get("", "head")
                .map_err(PORT.failing("reading an album's head sequence number"))?;
            sequence_from(head)
        })
    }
}

#[cfg(test)]
mod tests;
