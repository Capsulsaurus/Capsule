//! What an operator may do about abuse from the server's own command line.
//!
//! `capsule-server moderation …` (`crate::cli`) is the only caller: nothing here has a route. Every
//! act takes a [`Mode`], a dry run reports what the applied one would do, and an applied one leaves
//! a signed entry in the record its account reads ([`ModerationStore`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{ModerationAction, ModerationEvent, ModerationStore, Standing};
use crate::attestation::ReceiptSigner;
use crate::blob::ContentAddress;
use crate::gc::Mode;
use crate::index::{AssetIndex, BlobReference, HoldOutcome, ServingHold};
use crate::store::{AlbumId, AssetId, Clock, OwnerId, StoreError, UserId};

/// The operator's acts on accounts' standing and on what is served.
#[derive(Debug, Clone)]
pub struct ModerationAdministration {
    store: Arc<dyn ModerationStore>,
    index: Arc<dyn AssetIndex>,
    signer: Option<Arc<dyn ReceiptSigner>>,
    clock: Arc<dyn Clock>,
}

/// Why an act was not carried out.
#[derive(Debug, thiserror::Error)]
pub enum ActError {
    /// The host was given no key to sign the entry with, and no act goes unrecorded.
    #[error(
        "an act is recorded under the server's attestation key: set ATTESTATION_KEY_SEED as the \
         server has it"
    )]
    NoSigner,
    /// A store could not answer. Nothing was written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// An asset that holds the same bytes as another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// The asset.
    pub asset_id: AssetId,
    /// The account it is filed under.
    pub owner_id: OwnerId,
    /// Its album.
    pub album_id: AlbumId,
    /// The hold it is under now.
    pub hold: Option<ServingHold>,
}

impl From<BlobReference> for Holder {
    fn from(reference: BlobReference) -> Self {
        Self {
            asset_id: reference.asset_id,
            owner_id: reference.owner_id,
            album_id: reference.album_id,
            hold: reference.hold,
        }
    }
}

/// What a hold or a release came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldReport {
    /// No such asset.
    NoSuchAsset,
    /// The asset was as asked already. Nothing was recorded.
    Unchanged(HeldAsset),
    /// It is now, or would be.
    Applied(HeldAsset),
}

/// The asset an act was about, and the others with the same bytes, which the act left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldAsset {
    /// The account whose record says so.
    pub owner_id: OwnerId,
    /// Every other asset that references one of its blobs, by asset id.
    pub others: Vec<Holder>,
}

impl ModerationAdministration {
    /// The acts over the stores the server reads. Without a `signer` only dry runs work.
    pub fn new(
        store: Arc<dyn ModerationStore>,
        index: Arc<dyn AssetIndex>,
        signer: Option<Arc<dyn ReceiptSigner>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            index,
            signer,
            clock,
        }
    }

    /// The store, for the operator's report queue.
    pub fn store(&self) -> &dyn ModerationStore {
        self.store.as_ref()
    }

    fn signer(&self) -> Result<&dyn ReceiptSigner, ActError> {
        self.signer.as_deref().ok_or(ActError::NoSigner)
    }

    /// Suspend `user`, or lift the suspension. `false` when the account stood so already, and
    /// nothing was recorded.
    ///
    /// # Errors
    ///
    /// [`ActError`].
    #[tracing::instrument(skip(self, reason))]
    pub async fn suspend(
        &self,
        user: &UserId,
        suspend: bool,
        reason: Option<String>,
        mode: Mode,
    ) -> Result<bool, ActError> {
        let suspended = !self.store.standing(user).await?.may_write();
        if suspended == suspend {
            return Ok(false);
        }
        if mode == Mode::DryRun {
            return Ok(true);
        }
        let now = self.clock.now();
        let (action, standing) = if suspend {
            let since = Standing::Suspended { since: now };
            (ModerationAction::Suspended, since)
        } else {
            (ModerationAction::Reinstated, Standing::Active)
        };
        let event = ModerationEvent {
            user_id: user.clone(),
            action,
            asset_id: None,
            at: now,
            reason,
        };
        self.store
            .apply(event, Some(standing), self.signer()?)
            .await?;
        tracing::info!(%user, action = action.as_str(), "an operator changed an account's standing");
        Ok(true)
    }

    /// Put `asset` under `hold`, or lift the one it is under, and list the others with its bytes.
    ///
    /// # Errors
    ///
    /// [`ActError`].
    #[tracing::instrument(skip(self, reason))]
    pub async fn hold(
        &self,
        asset: &AssetId,
        hold: Option<ServingHold>,
        reason: Option<String>,
        mode: Mode,
    ) -> Result<HoldReport, ActError> {
        let Some(row) = self.index.read(asset).await? else {
            return Ok(HoldReport::NoSuchAsset);
        };
        let mut others = BTreeMap::new();
        for blob in &row.blobs {
            for holder in self.holders(&blob.address).await? {
                if holder.asset_id != *asset {
                    others.insert(holder.asset_id.clone(), holder);
                }
            }
        }
        let held = HeldAsset {
            owner_id: row.owner_id.clone(),
            others: others.into_values().collect(),
        };
        if row.hold == hold {
            return Ok(HoldReport::Unchanged(held));
        }
        if mode == Mode::DryRun {
            return Ok(HoldReport::Applied(held));
        }
        let event = ModerationEvent {
            user_id: UserId::new(row.owner_id.as_str()),
            action: match hold {
                Some(ServingHold::Takedown) => ModerationAction::TakenDown,
                Some(ServingHold::LegalHold) => ModerationAction::LegalHold,
                None => ModerationAction::HoldLifted,
            },
            asset_id: Some(asset.clone()),
            at: self.clock.now(),
            reason,
        };
        let outcome = self.store.apply_hold(event, hold, self.signer()?).await?;
        Ok(match outcome {
            HoldOutcome::Applied => HoldReport::Applied(held),
            HoldOutcome::Unchanged => HoldReport::Unchanged(held),
            HoldOutcome::NotFound => HoldReport::NoSuchAsset,
        })
    }

    /// Every asset that references `address`: what a peer's report names is a content address.
    ///
    /// # Errors
    ///
    /// [`ActError::Store`].
    pub async fn holders(&self, address: &ContentAddress) -> Result<Vec<Holder>, ActError> {
        let references = self.index.find_references(address).await?;
        Ok(references.into_iter().map(Holder::from).collect())
    }
}

#[cfg(test)]
mod tests;
