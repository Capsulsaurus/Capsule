//! What every push owes around its transfers, whichever client runs it: the album keys escrowed
//! before any asset leaves, the server's attestation keys checked against their pin, what the
//! server already holds, and the verified receipts kept in the library.
//!
//! [`push_bundle`](super::push_bundle) and [`push_lanes`](super::push_lanes) move blobs and know
//! none of this. A client that called them alone would leave assets on the server that no
//! recovery opens, and receipts nobody kept
//! ([Backup and recovery](https://docs/design/backup-recovery/#album-key-escrow),
//! [Durability](https://docs/design/transfer/durability/#custody-receipts)).
//!
//! Nothing here holds a workspace across the network: the caller lends it for the one step that
//! reads it, so a client whose workspace sits behind a lock keeps that lock short.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridVerifyingKey;
use capsule_core::crypto::receipts::CustodyReceipt;
use capsule_library::library::{
    KeyPinError, ReceiptStoreError, append_receipt, pin_attestation_keys,
};
use capsule_library::lifecycle::{LifecycleError, UploadBundle, Workspace};
use thiserror::Error;
use tracing::instrument;
use uuid::Uuid;

use super::bundle_blobs;
use crate::net::admission::{RequestClass, as_class};
use crate::recovery::{EscrowedAlbumKeys, RecoveryClient, RecoveryError};
use crate::staged::HeldBlobs;
use crate::verify::{AssetQuery, StorageVerifyClient, VerifyError};

/// The album key escrows a device has to store before it pushes, sealed, and the albums it
/// cannot cover.
#[derive(Debug, Default)]
pub struct SealedEscrows {
    /// Each album whose escrow the server lacks, or that this device strictly extends.
    to_store: Vec<(Uuid, Vec<u8>)>,
    /// Albums the server's escrow already covers.
    current: usize,
    /// Albums whose server escrow disagrees with this device or does not open for it.
    uncovered: Vec<Uuid>,
}

impl SealedEscrows {
    /// What `workspace` has to store, given the escrows the account holds.
    ///
    /// # Errors
    ///
    /// Any [`LifecycleError`] of sealing an album's keys.
    pub fn plan(
        workspace: &Workspace,
        held: &BTreeMap<Uuid, EscrowedAlbumKeys>,
    ) -> Result<Self, LifecycleError> {
        let sealed = held
            .iter()
            .map(|(album_id, escrowed)| (*album_id, escrowed.blob.clone()))
            .collect();
        let plan = workspace.plan_album_key_escrows(&sealed)?;
        Ok(Self {
            to_store: plan
                .to_store
                .into_iter()
                .map(|album_id| {
                    let at = held.get(&album_id).map_or(0, |held| held.generation);
                    let next = workspace.next_album_generation(&album_id, at)?;
                    let escrow = workspace.sign_album_key_escrow(&album_id, next)?;
                    Ok((album_id, escrow))
                })
                .collect::<Result<_, LifecycleError>>()?,
            current: plan.current,
            uncovered: plan.uncovered,
        })
    }
}

/// What [`escrow_album_keys`] left on the server.
#[derive(Debug, Default)]
pub struct AlbumKeyEscrows {
    /// Albums whose escrow was stored this run.
    pub stored: usize,
    /// Albums whose epochs the server's escrow does not cover: it disagrees with this device,
    /// does not open under its master key, or the account's escrows are full. Their assets must
    /// not be sent.
    pub uncovered: HashSet<Uuid>,
}

/// Bring the server's album key escrows (#741) level with this device: list what the account
/// holds (`GET /v1/auth/escrow/albums`), have `seal` plan and seal what is missing
/// ([`SealedEscrows::plan`]), and store it (`PUT /v1/auth/escrow/albums/{album_id}`). When another
/// device stored first, what it stored is read and planned against again. An escrow
/// is never shrunk: one that holds epochs this device lacks is left alone, and one that
/// disagrees with it is left alone and the album reported uncovered.
///
/// Run before any asset leaves the device, so the server never holds an asset whose album key
/// it does not also hold sealed under the master key — the property that lets a recovery open
/// every album the account has pushed.
///
/// # Errors
///
/// [`RecoveryError`] when the listing or a store is refused (except a full account, which leaves
/// that album uncovered), and whatever `seal` refuses.
#[instrument(skip_all)]
pub async fn escrow_album_keys<E: From<RecoveryError>>(
    recovery: &RecoveryClient,
    mut seal: impl FnMut(&BTreeMap<Uuid, EscrowedAlbumKeys>) -> Result<SealedEscrows, E>,
) -> Result<AlbumKeyEscrows, E> {
    let mut stored = 0;
    for attempt in 1.. {
        let held: BTreeMap<Uuid, EscrowedAlbumKeys> = recovery
            .list_album_keys()
            .await?
            .into_iter()
            .map(|escrowed| (escrowed.album_id, escrowed))
            .collect();
        let sealed = seal(&held)?;
        match store_sealed(recovery, sealed, &mut stored).await {
            Ok(outcome) => {
                tracing::info!(
                    escrowed = held.len(),
                    stored = outcome.stored,
                    uncovered = outcome.uncovered.len(),
                    "album keys: the server's album key escrows are brought level"
                );
                return Ok(outcome);
            }
            Err(error @ RecoveryError::GenerationConflict { .. }) if attempt < STORE_ATTEMPTS => {
                tracing::info!(%error, attempt, "album keys: another device stored first; reading again");
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("the last attempt returns")
}

/// How often [`escrow_album_keys`] reads and plans again before it reports that other devices
/// keep storing first.
const STORE_ATTEMPTS: u32 = 3;

/// Store every escrow of `sealed`, adding to `stored`.
async fn store_sealed(
    recovery: &RecoveryClient,
    sealed: SealedEscrows,
    stored: &mut usize,
) -> Result<AlbumKeyEscrows, RecoveryError> {
    let mut uncovered: HashSet<Uuid> = sealed.uncovered.into_iter().collect();
    for (album_id, blob) in &sealed.to_store {
        match recovery.store_album_keys(*album_id, blob).await {
            Ok(answer) => {
                *stored += 1;
                tracing::info!(
                    %album_id,
                    replaced = answer.replaced,
                    "album keys: the album's key escrow is current on the server"
                );
            }
            Err(error @ RecoveryError::AlbumKeysFull { .. }) => {
                tracing::warn!(%album_id, %error, "album keys: the account's escrows are full");
                uncovered.insert(*album_id);
            }
            Err(error) => return Err(error),
        }
    }
    tracing::debug!(
        current = sealed.current,
        "album keys: the others were covered already"
    );
    Ok(AlbumKeyEscrows {
        stored: *stored,
        uncovered,
    })
}

/// Why a server's attestation keys could not be used.
#[derive(Debug, Error)]
pub enum ServerKeysError {
    /// The endpoint has no origin to pin the keys under.
    #[error("the server endpoint {endpoint} has no origin to pin its keys under: {reason}")]
    Origin {
        /// The endpoint as configured.
        endpoint: String,
        /// Why it has none.
        reason: String,
    },
    /// The keys could not be fetched.
    #[error("the server's attestation keys could not be fetched: {0}")]
    Fetch(#[source] VerifyError),
    /// The published history does not extend the pinned one, or the pin could not be kept.
    #[error(transparent)]
    Pin(#[from] KeyPinError),
}

/// The canonical origin (`scheme://host[:port]`, default port elided, host lowercased) of the
/// server at `endpoint`: the key its attestation-key history is pinned under, so the same server
/// reached through a differently written endpoint shares one pin.
///
/// # Errors
///
/// [`ServerKeysError::Origin`] when `endpoint` is not a URL with a network origin.
pub fn server_origin(endpoint: &str) -> Result<String, ServerKeysError> {
    let refuse = |reason: String| ServerKeysError::Origin {
        endpoint: endpoint.to_owned(),
        reason,
    };
    let origin = url::Url::parse(endpoint)
        .map_err(|error| refuse(error.to_string()))?
        .origin();
    if !origin.is_tuple() {
        return Err(refuse("the URL has no network origin".to_owned()));
    }
    Ok(origin.ascii_serialization())
}

/// Fetch the published attestation-key history of the server at `endpoint` and check it against
/// the history the library at `root` pinned for its origin: pinned on first contact, extended by a
/// key a pinned one signed in, refused when a pinned key was dropped or replaced
/// ([`pin_attestation_keys`]). The returned pinned history is what every receipt and signed
/// attestation is verified under.
///
/// # Errors
///
/// Any [`ServerKeysError`]; nothing the server signs is to be trusted after one.
#[instrument(skip_all, fields(endpoint = %endpoint))]
pub async fn pinned_attestation_keys(
    verify: &StorageVerifyClient,
    endpoint: &str,
    root: &Path,
) -> Result<Vec<HybridVerifyingKey>, ServerKeysError> {
    let origin = server_origin(endpoint)?;
    let published = verify
        .fetch_attestation_keys()
        .await
        .map_err(ServerKeysError::Fetch)?;
    let pinned = pin_attestation_keys(root, &origin, &published)?;
    tracing::info!(
        %origin,
        published = published.keys.len(),
        pinned = pinned.keys.len(),
        unverified = pinned.unverified.len(),
        outcome = ?pinned.outcome,
        "attestation keys checked against the pin"
    );
    Ok(pinned.keys)
}

/// The blobs of `bundles` the server already holds for their asset, by its own storage verdict:
/// what a push resumes from when it has not read the feed. `bundles` is one batch
/// ([`PUSH_BATCH_BUNDLES`](super::PUSH_BATCH_BUNDLES)), well under what one request may ask.
///
/// # Errors
///
/// Any [`VerifyError`] of the request.
#[instrument(skip_all, fields(assets = bundles.len()))]
pub async fn held_blobs(
    verify: &StorageVerifyClient,
    bundles: &[UploadBundle],
) -> Result<HeldBlobs, VerifyError> {
    if bundles.is_empty() {
        return Ok(HeldBlobs::default());
    }
    let queries: Vec<AssetQuery> = bundles
        .iter()
        .map(|bundle| AssetQuery {
            asset_id: bundle.asset_id,
            blob_hashes: bundle_blobs(bundle)
                .iter()
                .filter_map(|(_, hash)| Hash32::from_hex(hash).ok())
                .collect(),
        })
        .collect();
    let mut held = HeldBlobs::default();
    for verdict in as_class(RequestClass::Index, verify.verify(&queries, false)).await? {
        let stored = verdict.blobs.iter().filter(|blob| blob.safely_stored());
        held.insert(verdict.asset_id, stored.map(|blob| blob.hash.to_hex()));
    }
    tracing::info!(
        asked = queries.iter().map(|q| q.blob_hashes.len()).sum::<usize>(),
        held = held.everything().len(),
        "push: server truth read off the storage verdicts"
    );
    Ok(held)
}

/// Keep `receipts`, already verified, beside the asset's provenance chain in the library at
/// `root`: evidence, so a push that cannot keep them has not finished.
///
/// # Errors
///
/// Any [`ReceiptStoreError`] of the log.
pub fn keep_receipts(
    root: &Path,
    capture_utc: Option<i64>,
    receipts: &[CustodyReceipt],
) -> Result<(), ReceiptStoreError> {
    for receipt in receipts {
        append_receipt(root, capture_utc, receipt)?;
    }
    tracing::debug!(receipts = receipts.len(), "push: custody receipts kept");
    Ok(())
}

#[cfg(test)]
mod tests;
