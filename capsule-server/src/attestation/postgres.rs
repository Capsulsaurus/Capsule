//! [`PostgresReceipts`] — the durable custody receipt log (#446).
//!
//! # One row per receipt
//!
//! `custody_receipts` keys each receipt on the hash its successor names it by, and projects out its
//! owner, version, position, upload and asset for the lookups the port makes. The receipt itself is
//! kept as its canonical CBOR, the exact bytes a client verifies, until the owner ledger holds them;
//! then the row keeps the ledger position instead (#1602).
//!
//! # Allocate, sign and append under one owner's lock
//!
//! [`ReceiptLog::issue`] is one operation because the position and the predecessor are inside
//! the signed core (see the module docs one level up). Here that is `issue_in` inside one
//! transaction — its own for `issue`, or the asset index's for a finalization, so the receipt
//! commits with the index rows it attests to. It locks the owner's row of `custody_receipt_heads`,
//! which holds the position and hash the next receipt links to. Two finalizations of one owner take
//! turns, and those of two owners never wait for each other (#1242).
//!
//! # Append-only is enforced below the port as well
//!
//! The port has no method that replaces or removes a receipt. The migration adds the other half:
//! a trigger that refuses `DELETE`, `TRUNCATE` and every `UPDATE` but the one that trades a
//! receipt's bytes for its ledger position, so a receipt is not rewritable by anything that reaches
//! the database without going through this adapter.

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::receipts::CustodyReceipt;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, QueryResult, Statement,
    TransactionTrait as _, Value,
};

use super::{
    FiledReceipt, ReceiptDraft, ReceiptLog, ReceiptPlace, ReceiptSigner, already_ledgered,
    chain_hash, filable, sign_receipt,
};
use crate::postgres::error::Port;
use crate::store::{AssetId, OwnerId, StoreError, StoreFuture, UploadId};

/// Which port is speaking, for every error this adapter raises.
const PORT: Port = Port {
    store: "receipts",
    record: "CustodyReceipt",
};

/// The durable receipt log.
#[derive(Debug, Clone)]
pub struct PostgresReceipts {
    connection: DatabaseConnection,
}

impl PostgresReceipts {
    /// A log over `connection`.
    pub fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }

    /// Every filed receipt `sql` selects.
    async fn rows(
        &self,
        doing: &'static str,
        sql: String,
        values: Vec<Value>,
    ) -> Result<Vec<FiledReceipt>, StoreError> {
        self.connection
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                sql,
                values,
            ))
            .await
            .map_err(PORT.failing(doing))?
            .iter()
            .map(|row| filed_from(row, doing))
            .collect()
    }
}

/// Begin a transaction, or say why not.
async fn begin(connection: &DatabaseConnection) -> Result<DatabaseTransaction, StoreError> {
    connection
        .begin()
        .await
        .map_err(PORT.failing("opening a transaction"))
}

/// The columns [`filed_from`] reads.
const COLUMNS: &str =
    "receipt_seq, receipt_version, receipt_hash, asset_id, owner_id, receipt, ledger_seq";

/// A `BIGINT` that is never negative.
fn unsigned(value: i64, what: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| PORT.undecodable(format!("{what} {value} is negative")))
}

/// `value` as the `BIGINT` a column holds.
fn column(value: u64, what: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Rejected {
        store: PORT.store,
        detail: format!("{what} {value} is past what a BIGINT holds"),
    })
}

/// A digest column.
fn digest(bytes: &[u8]) -> Result<Hash32, StoreError> {
    <[u8; 32]>::try_from(bytes)
        .map(Hash32)
        .map_err(|_| PORT.undecodable("a receipt hash is not 32 bytes"))
}

/// Decode one stored row, checking bytes it holds against the hash and position they are filed
/// under.
///
/// A receipt that disagrees with its row is a chain this adapter did not write, and is refused as
/// corrupt rather than served.
fn filed_from(row: &QueryResult, doing: &'static str) -> Result<FiledReceipt, StoreError> {
    let failed = PORT.failing(doing);
    let seq = unsigned(
        row.try_get("", "receipt_seq").map_err(&failed)?,
        "receipt position",
    )?;
    let version: i16 = row.try_get("", "receipt_version").map_err(&failed)?;
    let hash = digest(
        &row.try_get::<Vec<u8>>("", "receipt_hash")
            .map_err(&failed)?,
    )?;
    let asset_id: String = row.try_get("", "asset_id").map_err(&failed)?;
    let owner: Option<String> = row.try_get("", "owner_id").map_err(&failed)?;
    let bytes: Option<Vec<u8>> = row.try_get("", "receipt").map_err(&failed)?;
    let ledger_seq: Option<i64> = row.try_get("", "ledger_seq").map_err(&failed)?;
    let place = match (bytes, ledger_seq) {
        (Some(bytes), _) => {
            let receipt = CustodyReceipt::from_canonical_cbor(&bytes).map_err(|error| {
                PORT.undecodable(format!(
                    "receipt {seq} is not a canonical receipt ({error})"
                ))
            })?;
            if receipt.core.receipt_seq != seq || chain_hash(&receipt) != hash {
                return Err(PORT.undecodable(format!(
                    "the receipt filed at position {seq} is signed at position {}, or its hash \
                     is not the one it is filed under",
                    receipt.core.receipt_seq
                )));
            }
            ReceiptPlace::Held(Box::new(receipt))
        }
        (None, Some(at)) => ReceiptPlace::Ledger(unsigned(at, "ledger position")?),
        (None, None) => {
            return Err(PORT.undecodable(format!("receipt {seq} has neither bytes nor a place")));
        }
    };
    Ok(FiledReceipt {
        owner: owner.map(OwnerId::new),
        version: u16::try_from(version)
            .map_err(|_| PORT.undecodable(format!("receipt version {version} is negative")))?,
        seq,
        hash,
        asset_id: AssetId::new(asset_id),
        place,
    })
}

/// What is filed for `upload`, read through `connection`.
async fn filed_for<C: ConnectionTrait>(
    connection: &C,
    upload: &UploadId,
) -> Result<Option<FiledReceipt>, StoreError> {
    let doing = "reading an upload's receipt";
    connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!("SELECT {COLUMNS} FROM custody_receipts WHERE upload_id = $1"),
            [Value::from(upload.as_str().to_owned())],
        ))
        .await
        .map_err(PORT.failing(doing))?
        .map(|row| filed_from(&row, doing))
        .transpose()
}

/// Lock the head of `owner`'s chain until `transaction` ends, and answer the position and hash of
/// its last receipt.
async fn locked_head(
    transaction: &DatabaseTransaction,
    owner: &OwnerId,
) -> Result<Option<(u64, Hash32)>, StoreError> {
    let doing = "locking an owner's receipt chain";
    let failed = PORT.failing(doing);
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO custody_receipt_heads (owner_id, receipt_seq) VALUES ($1, 0) \
             ON CONFLICT (owner_id) DO NOTHING",
            [Value::from(owner.as_str().to_owned())],
        ))
        .await
        .map_err(&failed)?;
    let row = transaction
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT receipt_seq, receipt_hash FROM custody_receipt_heads \
             WHERE owner_id = $1 FOR UPDATE",
            [Value::from(owner.as_str().to_owned())],
        ))
        .await
        .map_err(&failed)?
        .ok_or_else(|| PORT.undecodable("an owner's chain head vanished under its lock"))?;
    let seq = unsigned(
        row.try_get("", "receipt_seq").map_err(&failed)?,
        "receipt position",
    )?;
    let hash: Option<Vec<u8>> = row.try_get("", "receipt_hash").map_err(&failed)?;
    hash.map(|hash| Ok((seq, digest(&hash)?))).transpose()
}

/// Move the head [`locked_head`] locked.
async fn move_head(
    transaction: &DatabaseTransaction,
    owner: &OwnerId,
    seq: i64,
    hash: &Hash32,
) -> Result<(), StoreError> {
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE custody_receipt_heads SET receipt_seq = $2, receipt_hash = $3 \
             WHERE owner_id = $1",
            [
                Value::from(owner.as_str().to_owned()),
                Value::from(seq),
                Value::from(hash.0.to_vec()),
            ],
        ))
        .await
        .map_err(PORT.failing("moving an owner's receipt chain"))?;
    Ok(())
}

/// Allocate, sign and append a receipt inside `transaction`, which the caller commits.
///
/// The body of [`ReceiptLog::issue`], and the half of finalization's one transaction that the
/// asset index runs after writing its rows (`crate::index::postgres`): the receipt and the rows
/// commit together or not at all. The owner's head stays locked until the caller's commit,
/// so the chain position allocated here is still the head when it becomes visible.
///
/// Idempotent per upload: a retried finalization gets the receipt it already has, or `None` when
/// that one moved to the owner ledger.
pub(crate) async fn issue_in(
    transaction: &DatabaseTransaction,
    draft: ReceiptDraft,
    signer: &dyn ReceiptSigner,
) -> Result<Option<CustodyReceipt>, StoreError> {
    // The critical section starts here and ends with the caller's transaction.
    let owner = draft.owner_id.clone();
    let head = locked_head(transaction, &owner).await?;

    // A retried finalization gets the receipt it already has, never a second one: two signed
    // statements about one custody event read as the server double-counting.
    if let Some(existing) = filed_for(transaction, &draft.upload_id).await? {
        tracing::debug!(
            upload_id = %draft.upload_id,
            receipt_seq = existing.seq,
            "a receipt was already issued for this upload; returning it"
        );
        return Ok(match existing.place {
            ReceiptPlace::Held(receipt) => Some(*receipt),
            ReceiptPlace::Ledger(_) => None,
        });
    }

    let receipt_seq = head.map_or(1, |(seq, _)| seq + 1);
    let column_seq = column(receipt_seq, "receipt position")?;
    let upload_id = draft.upload_id.clone();
    let receipt = sign_receipt(draft, signer, receipt_seq, head.map(|(_, hash)| hash));
    let bytes = receipt.to_canonical_cbor();
    let hash = chain_hash(&receipt);
    transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO custody_receipts \
             (receipt_seq, upload_id, asset_id, receipt, owner_id, receipt_version, receipt_hash) \
             VALUES ($1, $2, $3, $4, $5, 2, $6)",
            [
                Value::from(column_seq),
                Value::from(upload_id.as_str().to_owned()),
                Value::from(receipt.core.asset_id.clone()),
                Value::from(bytes),
                Value::from(owner.as_str().to_owned()),
                Value::from(hash.0.to_vec()),
            ],
        ))
        .await
        .map_err(PORT.failing("appending a receipt"))?;
    move_head(transaction, &owner, column_seq, &hash).await?;

    tracing::debug!(
        upload_id = %upload_id,
        asset = %receipt.core.asset_id,
        %owner,
        receipt_seq,
        "appended a custody receipt; it commits with its transaction"
    );
    Ok(Some(receipt))
}

/// When the newest version 1 receipt still held here was issued, to the microsecond the index
/// keeps.
///
/// Later receipts are not needed: each owner-ledger head records its instant
/// (`crate::index::AssetIndex::record_ledger_head`), and a receipt's ledger entry follows it.
/// Those that are no longer held are not either: `keep_newest_received` ran before they went.
pub(crate) async fn newest_received<C: ConnectionTrait>(
    connection: &C,
) -> Result<Option<jiff::Timestamp>, StoreError> {
    let doing = "reading the newest receipt";
    let newest = connection
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                "SELECT {COLUMNS} FROM custody_receipts \
                 WHERE receipt_version = 1 AND receipt IS NOT NULL \
                 ORDER BY receipt_seq DESC LIMIT 1"
            ),
        ))
        .await
        .map_err(PORT.failing(doing))?
        .map(|row| filed_from(&row, doing))
        .transpose()?;
    let Some(ReceiptPlace::Held(newest)) = newest.map(|filed| filed.place) else {
        return Ok(None);
    };
    let received: jiff::Timestamp = newest.core.received_at.parse().map_err(|error| {
        PORT.undecodable(format!(
            "the newest receipt's instant does not parse: {error}"
        ))
    })?;
    Ok(jiff::Timestamp::from_microsecond(received.as_microsecond()).ok())
}

/// Before a version 1 receipt of `owner` leaves the database, record in the owner's ledger head what
/// [`newest_received`] answers, unless some head has an instant already. Answers whether one is
/// recorded, or there is nothing to record.
///
/// The bytes hold the only instant the next boot can check its clock against until something new is
/// ledgered. An instant an operator said is wrong is replaced by the one it was acknowledged at.
///
/// This runs beside the serving process, whose append may record a newer instant after the look
/// below: the update takes the later of the two, as `record_ledger_head` does.
async fn keep_newest_received(
    transaction: &DatabaseTransaction,
    owner: &OwnerId,
) -> Result<bool, StoreError> {
    let doing = "keeping the newest receipt's instant";
    let recorded = transaction
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT 1 AS found FROM owner_ledger_heads WHERE recorded_at IS NOT NULL LIMIT 1",
        ))
        .await
        .map_err(PORT.failing(doing))?;
    if recorded.is_some() {
        return Ok(true);
    }
    let Some(newest) = newest_received(transaction).await? else {
        return Ok(true);
    };
    let kept = transaction
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE owner_ledger_heads SET recorded_at = GREATEST(recorded_at, COALESCE( \
               (SELECT MAX(acknowledged_at) FROM clock_acknowledgements WHERE recorded_at = $2), $2)) \
             WHERE owner_id = $1",
            [
                Value::from(owner.as_str().to_owned()),
                Value::from(newest.as_microsecond()),
            ],
        ))
        .await
        .map_err(PORT.failing(doing))?
        .rows_affected()
        > 0;
    if kept {
        tracing::info!(%owner, %newest, "kept the newest receipt's instant for the clock check at boot");
    }
    Ok(kept)
}

impl ReceiptLog for PostgresReceipts {
    fn issue<'a>(
        &'a self,
        draft: ReceiptDraft,
        signer: &'a dyn ReceiptSigner,
    ) -> StoreFuture<'a, CustodyReceipt> {
        Box::pin(async move {
            let transaction = begin(&self.connection).await?;
            let receipt = issue_in(&transaction, draft, signer)
                .await?
                .ok_or_else(already_ledgered)?;
            transaction
                .commit()
                .await
                .map_err(PORT.failing("committing a receipt"))?;

            tracing::info!(
                upload_id = %receipt.core.upload_id,
                asset = %receipt.core.asset_id,
                receipt_seq = receipt.core.receipt_seq,
                "issued a custody receipt"
            );
            Ok(receipt)
        })
    }

    fn filed_for_upload<'a>(
        &'a self,
        upload: &'a UploadId,
    ) -> StoreFuture<'a, Option<FiledReceipt>> {
        Box::pin(async move { filed_for(&self.connection, upload).await })
    }

    fn filed_for_asset<'a>(&'a self, asset: &'a AssetId) -> StoreFuture<'a, Vec<FiledReceipt>> {
        Box::pin(async move {
            self.rows(
                "reading an asset's receipts",
                format!(
                    "SELECT {COLUMNS} FROM custody_receipts WHERE asset_id = $1 \
                     ORDER BY receipt_version, receipt_seq"
                ),
                vec![Value::from(asset.as_str().to_owned())],
            )
            .await
        })
    }

    fn ledgered<'a>(&'a self, hash: &'a Hash32, ledger_seq: u64) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let doing = "noting a ledgered receipt";
            let ledger_seq = column(ledger_seq, "ledger position")?;
            let drop_bytes = |versions: &str| {
                Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    format!(
                        "UPDATE custody_receipts SET receipt = NULL, ledger_seq = $2 \
                         WHERE receipt_hash = $1 AND receipt IS NOT NULL \
                           AND receipt_version {versions}"
                    ),
                    [Value::from(hash.0.to_vec()), Value::from(ledger_seq)],
                )
            };
            let dropped = self
                .connection
                .execute_raw(drop_bytes("> 1"))
                .await
                .map_err(PORT.failing(doing))?;
            if dropped.rows_affected() > 0 {
                return Ok(());
            }
            let transaction = begin(&self.connection).await?;
            let owner = transaction
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT owner_id FROM custody_receipts WHERE receipt_hash = $1 \
                       AND receipt IS NOT NULL AND receipt_version = 1 AND owner_id IS NOT NULL",
                    [Value::from(hash.0.to_vec())],
                ))
                .await
                .map_err(PORT.failing(doing))?
                .map(|row| row.try_get::<String>("", "owner_id").map(OwnerId::new))
                .transpose()
                .map_err(PORT.failing(doing))?;
            let Some(owner) = owner else {
                return Ok(());
            };
            if !keep_newest_received(&transaction, &owner).await? {
                tracing::warn!(
                    %owner,
                    "an owner without a recorded ledger head keeps its receipt in the database \
                     until its ledger is next appended to"
                );
                return Ok(());
            }
            transaction
                .execute_raw(drop_bytes("= 1"))
                .await
                .map_err(PORT.failing(doing))?;
            transaction.commit().await.map_err(PORT.failing(doing))
        })
    }

    fn refile<'a>(
        &'a self,
        owner: &'a OwnerId,
        receipt: &'a CustodyReceipt,
        ledger_seq: u64,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let version = filable(owner, receipt)?;
            let seq = column(receipt.core.receipt_seq, "receipt position")?;
            let hash = chain_hash(receipt);
            let transaction = begin(&self.connection).await?;
            let head = locked_head(&transaction, owner).await?;
            let filed = transaction
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "INSERT INTO custody_receipts (receipt_seq, upload_id, asset_id, owner_id, \
                     receipt_version, receipt_hash, ledger_seq) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                    [
                        Value::from(seq),
                        Value::from(receipt.core.upload_id.clone()),
                        Value::from(receipt.core.asset_id.clone()),
                        Value::from(owner.as_str().to_owned()),
                        Value::from(version),
                        Value::from(hash.0.to_vec()),
                        Value::from(column(ledger_seq, "ledger position")?),
                    ],
                ))
                .await
                .map_err(PORT.failing("filing a receipt again"))?
                .rows_affected()
                > 0;
            if !filed {
                let upload = UploadId::new(receipt.core.upload_id.as_str());
                let known = filed_for(&transaction, &upload).await?;
                if known.is_none_or(|known| known.hash != hash) {
                    tracing::warn!(
                        %owner,
                        receipt_seq = receipt.core.receipt_seq,
                        ledger_seq,
                        "another receipt stands where the ledger's receipt belongs; the ledger's is \
                         left out of the database"
                    );
                }
            }
            if filed && version > 1 && head.is_none_or(|(at, _)| at < receipt.core.receipt_seq) {
                move_head(&transaction, owner, seq, &hash).await?;
            }
            transaction
                .commit()
                .await
                .map_err(PORT.failing("filing a receipt again"))?;
            Ok(filed)
        })
    }

    fn owners(&self, held: bool) -> StoreFuture<'_, Vec<OwnerId>> {
        Box::pin(async move {
            let doing = "listing the owners with receipts";
            let only = if held { " AND receipt IS NOT NULL" } else { "" };
            self.connection
                .query_all_raw(Statement::from_string(
                    DbBackend::Postgres,
                    format!(
                        "SELECT DISTINCT owner_id FROM custody_receipts \
                         WHERE owner_id IS NOT NULL{only} ORDER BY owner_id"
                    ),
                ))
                .await
                .map_err(PORT.failing(doing))?
                .iter()
                .map(|row| {
                    row.try_get::<String>("", "owner_id")
                        .map(OwnerId::new)
                        .map_err(PORT.failing(doing))
                })
                .collect()
        })
    }

    fn page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: Option<(u16, u64)>,
        limit: usize,
    ) -> StoreFuture<'a, Vec<FiledReceipt>> {
        Box::pin(async move {
            let (version, seq) = after.unwrap_or((0, 0));
            self.rows(
                "reading an owner's receipts",
                format!(
                    "SELECT {COLUMNS} FROM custody_receipts \
                     WHERE owner_id = $1 AND (receipt_version, receipt_seq) > ($2, $3) \
                     ORDER BY receipt_version, receipt_seq LIMIT $4"
                ),
                vec![
                    Value::from(owner.as_str().to_owned()),
                    Value::from(i32::from(version)),
                    Value::from(column(seq, "receipt position")?),
                    Value::from(i64::try_from(limit).unwrap_or(i64::MAX)),
                ],
            )
            .await
        })
    }
}

#[cfg(test)]
mod tests;
