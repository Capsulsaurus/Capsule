//! The verdict on a synced asset: `capsule sync` lists nothing it has not verified
//! ([Write Authorization — W1](https://docs/design/cryptography/write-authorization/#verify_asset)).
//!
//! The feed is the server's word. What makes an asset real is a chain of records, each signed by a
//! device of the account under a write key its album attests, back to a `create`. Checking that
//! takes the library, which holds the album's authority and the device directory. So an entry is
//! judged when a sync has the library open, and an entry nothing has judged is kept and not listed.
//!
//! An entry that does not verify is held, never dropped, and replaces nothing: an asset that was
//! verified before stays listed as it was. Every held entry is judged again by each sync that has
//! the library, because most reasons pass: a key arrives, the directory is refreshed, the build is
//! updated.

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::primitives::ProtocolDate;
use capsule_core::crypto::provenance::{
    Action, ManifestCore, NewerVersion, ProvenanceRecord, RecordDecodeError,
};
use capsule_core::crypto::verify_asset::{PendingReason, RejectReason};
use capsule_library::lifecycle::{QuarantineReason, SyncApplyOutcome, VerifiedHead, Workspace};
use capsule_sdk::fetch::{HttpBlobSource, RangedFetcher};
use capsule_sdk::sync::{ChangeKind, FeedEntry, HistoryError, fetch_history};
use serde::Serialize;
use uuid::Uuid;

use crate::peering_state::feed_asset_uuid;

/// Whether a held entry may still verify as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldState {
    /// Nothing is known to be wrong. It was not judged yet, or something it needs is missing.
    Pending,
    /// It was judged and refused.
    Quarantined,
}

impl HoldState {
    /// The name stored and shown.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Quarantined => "quarantined",
        }
    }

    /// The state stored under `name`. An unknown name is one this build does not write.
    pub(crate) fn from_name(name: &str) -> Self {
        if name == Self::Pending.as_str() {
            Self::Pending
        } else {
            Self::Quarantined
        }
    }
}

/// Why an entry is held: a stable name to switch on, and the detail for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// Pending or refused.
    pub state: HoldState,
    /// The stable name of the reason.
    pub reason: &'static str,
    /// What was found, in English.
    pub detail: String,
}

impl Hold {
    pub(crate) fn pending(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state: HoldState::Pending,
            reason,
            detail: detail.into(),
        }
    }

    fn quarantined(reason: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state: HoldState::Quarantined,
            reason,
            detail: detail.into(),
        }
    }

    /// The hold of an entry no library was open to judge.
    #[must_use]
    pub fn no_library() -> Self {
        Self::pending(Self::NO_LIBRARY, "no library was open to verify it")
    }

    /// The hold of an entry a newer version of Capsule made. It is kept as it was served and judged
    /// again after an update.
    fn newer_version(newer: NewerVersion) -> Self {
        Self::pending(Self::NEWER, newer.to_string())
    }

    /// The hold of an entry whose chain could not be walked back. A record of a newer version on
    /// the way makes it that version's, and a damaged one refuses it.
    pub(crate) fn unwalked(error: &HistoryError) -> Self {
        match error {
            HistoryError::Newer { newer, .. } => Self::newer_version(*newer),
            HistoryError::Malformed { .. } => {
                Self::quarantined("malformed_manifest", error.to_string())
            }
            _ if error.is_gone() => Self::pending(Self::HISTORY_GONE, error.to_string()),
            _ => Self::pending(Self::HISTORY_UNAVAILABLE, error.to_string()),
        }
    }

    /// The reason of an entry a newer version of Capsule made.
    pub(crate) const NEWER: &'static str = "newer_version";

    /// The hold of an asset synced by a build that verified nothing, until the feed has been drained
    /// again.
    #[must_use]
    pub(crate) fn never_judged() -> Self {
        Self::pending(
            "never_verified",
            "it was synced before records were verified",
        )
    }

    /// The hold of such an asset once the whole feed was drained again and served nothing to verify
    /// it by. Another sync changes nothing.
    #[must_use]
    pub(crate) fn server_behind() -> Self {
        Self::pending(
            Self::SERVER_BEHIND,
            "the server serves no record that follows the one this device synced before",
        )
    }

    /// The served record does not follow the head this device verified before.
    pub(crate) const STALE: &'static str = "stale";

    /// The album is held here, and the epoch the asset is of, or its key, is not.
    pub(crate) const AWAITING_KEYS: &'static str = "awaiting_keys";
    /// No key of the album is held here.
    pub(crate) const UNKNOWN_ALBUM: &'static str = "unknown_album";

    /// Whether the entry waits for a key that another device holds.
    pub(crate) fn waits_for_a_key(&self) -> bool {
        [Self::AWAITING_KEYS, Self::UNKNOWN_ALBUM].contains(&self.reason)
    }

    /// Whether nothing was judged of the entry, so that what it waited for before still stands.
    pub(crate) fn judged_nothing(&self) -> bool {
        [
            Self::NO_LIBRARY,
            Self::NO_RECORD,
            Self::HISTORY_UNAVAILABLE,
            Self::HISTORY_GONE,
            Self::LIBRARY_UNREADABLE,
        ]
        .contains(&self.reason)
    }

    /// Whether the entry was found to follow the head it was judged from, and waits for something
    /// else.
    pub(crate) fn follows_the_head(&self) -> bool {
        self.state == HoldState::Pending
            && self.reason != Self::NEWER
            && (!self.judged_nothing() || self.reason == Self::LIBRARY_UNREADABLE)
    }

    /// Whether the entry gives way to a later one of its asset that verified: it was refused, or
    /// the server said that it has nothing left to show that it follows that one. A history that
    /// could not be had for any other reason may be there at the next sync, so it gives way to
    /// nothing.
    pub(crate) fn gives_way(&self) -> bool {
        self.state == HoldState::Quarantined
            || [Self::NO_RECORD, Self::HISTORY_GONE].contains(&self.reason)
    }

    const NO_LIBRARY: &'static str = "library_not_open";
    const NO_RECORD: &'static str = "no_record";
    /// The earlier records could not be had, and nothing says that they never will be.
    pub(crate) const HISTORY_UNAVAILABLE: &'static str = "history_unavailable";
    /// The server said that it no longer has an earlier record.
    pub(crate) const HISTORY_GONE: &'static str = "history_gone";
    const LIBRARY_UNREADABLE: &'static str = "library_unreadable";

    /// The reason of [`server_behind`](Self::server_behind).
    pub(crate) const SERVER_BEHIND: &'static str = "server_behind";
}

/// One entry as it is judged, off the feed or out of the store.
#[derive(Debug, Clone)]
pub(crate) struct Claim {
    /// The feed's id for the asset.
    pub(crate) asset: Vec<u8>,
    /// The feed's id for the album.
    pub(crate) album: Vec<u8>,
    /// The served head record.
    pub(crate) record: Vec<u8>,
    /// The address the feed gives for the original, when it names one.
    pub(crate) original: Option<Hash32>,
    /// Whether the feed says the asset is deleted.
    pub(crate) deleted: bool,
}

impl Claim {
    /// What `entry` claims.
    pub(crate) fn of(entry: &FeedEntry) -> Self {
        let original = entry.blobs.original.as_ref();
        Self {
            asset: entry.asset_id.clone(),
            album: entry.album_id.clone(),
            record: entry.manifest_cbor.clone(),
            original: original.and_then(|blob| Hash32::from_hex(&blob.ciphertext_hash).ok()),
            deleted: entry.kind == ChangeKind::Deleted,
        }
    }
}

/// What of `record`, a record as it was served, a newer version of Capsule wrote: its schema, or the
/// protocol it is signed under. `None` for one this build reads, or that is damaged.
pub(crate) fn newer_version(record: &[u8]) -> Option<NewerVersion> {
    match ProvenanceRecord::decode(record) {
        Err(RecordDecodeError::Newer(newer)) => Some(newer),
        Err(RecordDecodeError::Malformed(_)) => None,
        Ok(record) => match ProtocolDate::of(&record.manifest.core.protocol_version) {
            ProtocolDate::Newer(date) => Some(NewerVersion::Protocol(date)),
            ProtocolDate::Implemented | ProtocolDate::Malformed => None,
        },
    }
}

/// Judges claims against one library, fetching the earlier records of a chain from the server.
pub(crate) struct Judge<'a> {
    /// `None` when no library is open, and everything is then held. That a newer version wrote an
    /// entry is seen all the same.
    pub(crate) library: Option<&'a Workspace>,
    /// Where earlier records are.
    pub(crate) chains: &'a HttpBlobSource,
    /// How they are fetched.
    pub(crate) fetcher: &'a RangedFetcher,
}

impl Judge<'_> {
    /// Whether `claim` verifies, from `verified`, the head of the asset verified before, or from its
    /// `create`.
    ///
    /// # Errors
    ///
    /// The [`Hold`] to keep it under.
    pub(crate) async fn judge(
        &self,
        claim: &Claim,
        verified: Option<VerifiedHead>,
    ) -> Result<(), Hold> {
        let Some(library) = self.library else {
            return Err(
                newer_version(&claim.record).map_or_else(Hold::no_library, Hold::newer_version)
            );
        };
        if claim.record.is_empty() {
            return Err(Hold::pending(
                Hold::NO_RECORD,
                "the server serves no record for it",
            ));
        }
        let record = ProvenanceRecord::decode(&claim.record).map_err(|error| match error {
            RecordDecodeError::Newer(newer) => Hold::newer_version(newer),
            RecordDecodeError::Malformed(_) => {
                Hold::quarantined("malformed_manifest", error.to_string())
            }
        })?;
        if feed_asset_uuid(&claim.asset) != Some(record.asset_id) {
            return Err(Hold::quarantined(
                "wrong_asset",
                format!("the record is of asset {}", record.asset_id),
            ));
        }
        if claim.deleted != (record.manifest.core.action == Action::Delete) {
            return Err(Hold::quarantined(
                "wrong_change",
                "the feed and the signed record disagree on whether the asset is deleted",
            ));
        }
        // Before its chain is fetched: a server that cannot serve that leaves it a newer version's.
        if let Some(newer) = newer_version(&claim.record) {
            return Err(Hold::newer_version(newer));
        }
        let head = verified.map(|verified| verified.record);
        if head == Some(hash_bytes(&claim.record)) {
            return Ok(());
        }
        let album = feed_asset_uuid(&claim.album)
            .ok_or_else(|| Hold::quarantined("wrong_album", "the album's id is not a UUID"))?;
        let (records, from) = self.chain(claim, &record.manifest.core, verified).await?;
        self.verdict(library, album, &records, claim, from)
    }

    /// The records from the one after `verified`, or from the `create`, to the claimed head, and
    /// the head they are to be judged from.
    ///
    /// Where a checkpoint came after `verified`, that is the `create`: it says who may sign one.
    /// The checkpoint may stand for `verified` itself, which the server then no longer serves.
    async fn chain(
        &self,
        claim: &Claim,
        core: &ManifestCore,
        verified: Option<VerifiedHead>,
    ) -> Result<(Vec<Vec<u8>>, Option<VerifiedHead>), Hold> {
        let head = verified.map(|verified| verified.record);
        if core.checkpoint.is_none() && core.prior_provenance_hash == head {
            return Ok((vec![claim.record.clone()], verified));
        }
        let mut records = fetch_history(self.fetcher, self.chains, &claim.record)
            .await
            .map_err(|error| Hold::unwalked(&error))?;
        records.push(claim.record.clone());
        after_verified(records, verified)
    }

    fn verdict(
        &self,
        library: &Workspace,
        album: Uuid,
        records: &[Vec<u8>],
        claim: &Claim,
        verified: Option<VerifiedHead>,
    ) -> Result<(), Hold> {
        // What only this workspace can fail at says nothing about the entry.
        let judged = library
            .verify_remote_chain(album, records, claim.original, verified)
            .map_err(|error| Hold::pending(Hold::LIBRARY_UNREADABLE, error.to_string()))?;
        match judged {
            Ok(()) | Err(SyncApplyOutcome::Applied(_)) => Ok(()),
            // The library purged it, so a delete takes nothing back.
            Err(SyncApplyOutcome::Quarantined(QuarantineReason::Purged(_))) if claim.deleted => {
                Ok(())
            }
            Err(SyncApplyOutcome::Pending(reason)) => {
                let code = match reason {
                    PendingReason::NotAdmitted => "not_admitted",
                    PendingReason::AmkNotYetLocal => Hold::AWAITING_KEYS,
                    PendingReason::NewerManifestVersion | PendingReason::NewerProtocolVersion => {
                        Hold::NEWER
                    }
                };
                Err(Hold::pending(code, format!("{reason:?}")))
            }
            Err(SyncApplyOutcome::Quarantined(reason)) => Err(hold_of(&reason)),
        }
    }
}

/// What of a whole chain is left to judge after `verified`, and from where ([`Judge::chain`]).
fn after_verified(
    mut records: Vec<Vec<u8>>,
    verified: Option<VerifiedHead>,
) -> Result<(Vec<Vec<u8>>, Option<VerifiedHead>), Hold> {
    let Some(head) = verified.map(|verified| verified.record) else {
        return Ok((records, None));
    };
    let cores: Vec<Option<ManifestCore>> = records
        .iter()
        .map(|record| Some(ProvenanceRecord::decode(record).ok()?.manifest.core))
        .collect();
    let next = records
        .iter()
        .position(|record| hash_bytes(record) == head)
        .map(|at| at + 1)
        .or_else(|| {
            cores
                .iter()
                .position(|core| core.as_ref().is_some_and(|core| core.follows(&head)))
        })
        .ok_or_else(|| {
            Hold::quarantined(Hold::STALE, "its chain does not hold the verified head")
        })?;
    if cores[next..]
        .iter()
        .flatten()
        .any(|core| core.checkpoint.is_some())
    {
        return Ok((records, None));
    }
    records.drain(..next);
    Ok((records, verified))
}

/// The hold a library's refusal asks for.
fn hold_of(reason: &QuarantineReason) -> Hold {
    let detail = format!("{reason:?}");
    match reason {
        QuarantineReason::UnknownAlbum(_) => Hold::pending(Hold::UNKNOWN_ALBUM, detail),
        QuarantineReason::NewerVersion(newer) => Hold::newer_version(*newer),
        QuarantineReason::MalformedManifest(_) => Hold::quarantined("malformed_manifest", detail),
        QuarantineReason::LegacyInheritedDevice { .. } => {
            Hold::quarantined("legacy_inherited_device", detail)
        }
        QuarantineReason::Purged(_) => Hold::quarantined("purged", detail),
        // An epoch the album's ledger here does not name. Another device may have opened it, and its
        // keys come with the album's escrow.
        QuarantineReason::Rejected(RejectReason::WrongEpoch) => {
            Hold::pending(Hold::AWAITING_KEYS, detail)
        }
        QuarantineReason::Rejected(_)
        | QuarantineReason::Binding(_)
        | QuarantineReason::MalformedSidecar(_)
        | QuarantineReason::SidecarSignature => Hold::quarantined("rejected", detail),
    }
}

#[cfg(test)]
mod tests;
