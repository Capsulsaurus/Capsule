//! [`ContentAddress`] ⇄ `BYTEA`, the 32 raw bytes of the digest (#1600).
//!
//! Every column that holds one carries a check that it is 32 bytes long, so text bound by mistake
//! is refused by the database and never stored. Bytes order as their hex does, so `ORDER BY` on
//! such a column is the order [`ContentAddress`] itself has, with no `COLLATE`.

use capsule_core::crypto::hash::Hash32;
use sea_orm::sea_query::ArrayType;
use sea_orm::{ColIdx, DbErr, QueryResult, TryGetError, TryGetable, Value};

use super::error::Port;
use crate::blob::ContentAddress;
use crate::store::StoreError;

impl From<&ContentAddress> for Value {
    fn from(address: &ContentAddress) -> Self {
        Self::Bytes(Some(address.digest().0.to_vec()))
    }
}

impl TryGetable for ContentAddress {
    fn try_get_by<I: ColIdx>(row: &QueryResult, index: I) -> Result<Self, TryGetError> {
        let bytes = Vec::<u8>::try_get_by(row, index)?;
        <[u8; 32]>::try_from(bytes.as_slice())
            .map(|digest| Self::from_digest(&Hash32(digest)))
            .map_err(|_| {
                TryGetError::DbErr(DbErr::Type(format!(
                    "{} bytes are not a content address",
                    bytes.len()
                )))
            })
    }
}

/// `address`, or a `NULL` of its column's type.
pub(crate) fn optional(address: Option<&ContentAddress>) -> Value {
    address.map_or(Value::Bytes(None), Value::from)
}

/// `addresses` as one `BYTEA[]`.
pub(crate) fn array<'a>(addresses: impl IntoIterator<Item = &'a ContentAddress>) -> Value {
    Value::Array(
        ArrayType::Bytes,
        Some(Box::new(addresses.into_iter().map(Value::from).collect())),
    )
}

/// The address `hex` spells, for a record that carries it as text.
///
/// # Errors
///
/// [`StoreError::Corrupt`] when it spells none, which no caller that validated its request meets.
pub(crate) fn from_hex(port: Port, hex: &str) -> Result<ContentAddress, StoreError> {
    ContentAddress::parse(hex)
        .map_err(|error| port.undecodable(format!("`{hex}` is not a content address: {error}")))
}
