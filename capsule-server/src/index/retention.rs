//! When a trashed asset may be purged: the one rule every path that applies a `delete` uses.
//!
//! The deleter signs how long the asset stays recoverable. The server counts that window from
//! when it received the delete, on its own clock, so a device's clock moves nothing: neither one
//! running behind, which would close the window early, nor one running ahead, which would hold the
//! bytes for longer than was asked. A deleter who neither made the asset nor owns the album gets
//! at least the album's own window, and moves no window that is already running
//! (design/authorization.md, D4). So does a delete whose deleter the server never identified: one a
//! re-announced chain holds under somebody else's head.
//!
//! Nobody goes under the server's own minimum (design/organization/deletion.md, T8). A device's key
//! is enough to sign a `delete`, so without it a thief of one device could have photos destroyed at
//! once. The minimum is applied here and nowhere else.
//!
//! The live index applies the rule inside its transaction. The ledger records what it was given
//! ([`DeleteTerms`]), so a rebuild reaches the same instant.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{AssetRow, AssetState, LifecycleOp};
use crate::store::{OwnerId, UserId, deadline};

/// Who a write is by, and how long the album it is in keeps a deleted asset: what the window of a
/// `delete` is judged with, beside the window it asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteTerms {
    /// The account the server took the delete from. `None` when it only read a name in a record
    /// somebody else announced, which decides nothing.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "account_out",
        deserialize_with = "account_in"
    )]
    pub by: Option<UserId>,
    /// How long the album keeps a deleted asset, in seconds.
    pub album_retention_secs: u64,
    /// The least time this server kept any deleted asset for when it took the write, in seconds.
    /// Absent from an entry of a server that had no minimum, and then 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub min_retention_secs: u64,
}

// `skip_serializing_if` hands over a reference.
fn is_zero(secs: &u64) -> bool {
    *secs == 0
}

fn account_out<S: Serializer>(account: &Option<UserId>, to: S) -> Result<S::Ok, S::Error> {
    account.as_ref().map(UserId::as_str).serialize(to)
}

fn account_in<'de, D: Deserializer<'de>>(from: D) -> Result<Option<UserId>, D::Error> {
    Ok(Option::<String>::deserialize(from)?.map(UserId::new))
}

impl DeleteTerms {
    /// The terms of a write by the album's owner, in an album with the default window and on a
    /// server with no minimum.
    #[must_use]
    pub fn by_owner(owner: &OwnerId) -> Self {
        Self {
            by: Some(UserId::new(owner.as_str())),
            album_retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
            min_retention_secs: 0,
        }
    }

    /// Whether the deleter decides the window: it made the asset, or owns the album. An asset
    /// whose creator is not on record was made by nobody who asks, and a deleter who is not on
    /// record is neither.
    fn decides(&self, owner: &OwnerId, created_by: Option<&UserId>) -> bool {
        self.by
            .as_ref()
            .is_some_and(|by| by.as_str() == owner.as_str() || created_by == Some(by))
    }

    /// When an asset may be purged after a delete received at `at`, or `None` for never.
    /// `asked` is the end of the window the deleter asked for, counted from `at`, and `running` the
    /// deadline of the delete it follows, `None` for an asset that was not in the trash.
    ///
    /// The minimum is counted from `at` for a second delete too, so whoever shortens a window that
    /// is running leaves the owner at least that long from then.
    #[must_use]
    pub fn deadline(
        &self,
        owner: &OwnerId,
        created_by: Option<&UserId>,
        running: Option<Option<Timestamp>>,
        asked: Option<Timestamp>,
        at: Timestamp,
    ) -> Option<Timestamp> {
        let decides = self.decides(owner, created_by);
        let asked = asked.map(|asked| {
            let least = if decides {
                self.min_retention_secs
            } else {
                self.min_retention_secs.max(self.album_retention_secs)
            };
            let least = i64::try_from(least).unwrap_or(i64::MAX);
            asked.max(deadline(at, SignedDuration::from_secs(least)))
        });
        match running {
            None => asked,
            Some(running) if !decides => running,
            // An earlier end is the only change a second delete makes.
            Some(running) => match (running, asked) {
                (Some(running), Some(asked)) => Some(running.min(asked)),
                (running, asked) => running.or(asked),
            },
        }
    }
}

/// The deadline `op`, a `delete`, leaves on `row` as it stood before it.
pub(super) fn after_delete(row: &AssetRow, op: &LifecycleOp) -> Option<Timestamp> {
    let running = (row.state == AssetState::Tombstoned).then_some(row.retention_until);
    let until = op.terms.deadline(
        &row.owner_id,
        row.created_by.as_ref(),
        running,
        op.retention_until,
        op.at,
    );
    tracing::debug!(
        asset = %row.asset_id,
        by = ?op.terms.by,
        asked = ?op.retention_until,
        album_secs = op.terms.album_retention_secs,
        min_secs = op.terms.min_retention_secs,
        ?running,
        ?until,
        "a delete's retention window was counted from its receipt"
    );
    until
}

#[cfg(test)]
mod tests;
