//! `capsule album late`: the changes that came after their epoch closed, and the user's word on
//! them ([Closing an Epoch]).
//!
//! A late record is in one of two places. The library holds it when the photo was there before the
//! record was found late, and the local store holds it when the feed served it to a sync. Both are
//! listed together, and admitting a photo admits what is late in both.
//!
//! [Closing an Epoch]: https://docs/design/cryptography/write-authorization/#closing-an-epoch

use std::collections::BTreeMap;

use capsule_core::crypto::provenance::ProvenanceRecord;
use capsule_library::lifecycle::{
    LateAdmission, LateRecord, LifecycleError, QuarantineReason, RemoteHead, SyncApplyOutcome,
    Workspace,
};
use capsule_sdk::auth::Session;
use capsule_sdk::fetch::{FetchError, RangedFetcher};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::sync::{HistoryError, fetch_history, history_sources};
use colored::Colorize as _;
use serde::Serialize;
use uuid::Uuid;

use crate::cli::AlbumArgs;
use crate::db::{LocalDb, init_sqlite};
use crate::failure::failed;
use crate::output::{Done, print_json};
use crate::peering_state::feed_asset_uuid;
use crate::remote::{self, RemoteConfig, RemoteError};
use crate::restore::MAX_METADATA_BLOB_BYTES;
use crate::session::SessionStore;
use crate::syncverify::Claim;
use crate::{describe_remote_error, session_store, syncstore};

/// A photo with changes that wait for the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatePhoto {
    /// The photo.
    pub asset_id: Uuid,
    /// Its album.
    pub album_id: Uuid,
    /// The album's name, when the library knows the album.
    pub album: Option<String>,
    /// Whether the library shows the photo with these changes. Otherwise a sync holds them back.
    pub in_library: bool,
    /// The changes. Of what a sync holds back, the newest record of each entry the server sent.
    pub records: Vec<LateRecord>,
}

/// Why a photo could not be admitted.
#[derive(Debug, thiserror::Error)]
pub enum LateError {
    /// No change of the photo waits.
    #[error("no change of photo {0} waits for you; run `capsule sync`, then `capsule album late`")]
    NothingWaits(Uuid),
    /// A record of the photo is wrong in another way than being late.
    #[error("photo {asset} was not admitted, because it does not verify: {why}")]
    Refused {
        /// The photo.
        asset: Uuid,
        /// What was found.
        why: String,
    },
    /// What the server has of the photo could not be fetched.
    #[error("photo {asset} was not admitted, because its {what} could not be fetched: {source}")]
    Fetch {
        /// The photo.
        asset: Uuid,
        /// What of it.
        what: &'static str,
        /// The failure.
        source: FetchError,
    },
    /// The library, the server or the store failed.
    #[error(transparent)]
    Remote(#[from] RemoteError),
}

impl From<LifecycleError> for LateError {
    fn from(error: LifecycleError) -> Self {
        Self::Remote(error.into())
    }
}

/// The photos with changes that wait for the user, by id.
///
/// # Errors
///
/// A local store that cannot be read.
pub async fn list(ws: &Workspace, db: &LocalDb) -> Result<Vec<LatePhoto>, RemoteError> {
    let mut photos: BTreeMap<Uuid, LatePhoto> = BTreeMap::new();
    for asset in ws.late_assets() {
        photos.insert(
            asset.asset_id,
            LatePhoto {
                asset_id: asset.asset_id,
                album_id: asset.album_id,
                album: ws.album_name(&asset.album_id).map(str::to_owned),
                in_library: true,
                records: asset.records,
            },
        );
    }
    for claim in syncstore::late_entries(db).await? {
        let (Some(asset_id), Some(album_id), Ok(record)) = (
            feed_asset_uuid(&claim.asset),
            feed_asset_uuid(&claim.album),
            ProvenanceRecord::decode(&claim.record),
        ) else {
            tracing::warn!("a held entry that waits for an admission could not be read");
            continue;
        };
        // What the library took since is judged there.
        if holds(ws, &asset_id, &record) {
            continue;
        }
        let photo = photos.entry(asset_id).or_insert_with(|| LatePhoto {
            asset_id,
            album_id,
            album: ws.album_name(&album_id).map(str::to_owned),
            in_library: false,
            records: Vec::new(),
        });
        photo.records.push(LateRecord::from(&record.manifest));
    }
    Ok(photos.into_values().collect())
}

fn holds(ws: &Workspace, asset_id: &Uuid, record: &ProvenanceRecord) -> bool {
    let hash = record.record_hash();
    ws.asset(asset_id).is_some_and(|asset| {
        let records = asset.chain.records();
        records.iter().any(|held| held.record_hash() == hash)
    })
}

/// Admit every late change of `asset`, and judge what the last sync held back once more. Returns
/// how many records were admitted. The server is asked only for what a sync holds back.
///
/// # Errors
///
/// [`LateError`]. What was admitted before a failure stays admitted, and the same call goes on
/// from there.
pub async fn admit(
    remote: &RemoteConfig,
    store: &SessionStore,
    ws: &mut Workspace,
    db: &LocalDb,
    asset: Uuid,
) -> Result<usize, LateError> {
    let mut admitted = match ws.admit_held_asset(&asset) {
        Ok(admitted) => admitted,
        Err(LifecycleError::NotFound(_)) => 0,
        Err(error) => return Err(error.into()),
    };
    // The latest entry comes with the whole chain before it, so with every earlier one.
    let waiting = syncstore::late_entries(db)
        .await
        .map_err(RemoteError::from)?
        .into_iter()
        .rfind(|claim| feed_asset_uuid(&claim.asset) == Some(asset));
    let Some(claim) = waiting else {
        return if admitted == 0 {
            Err(LateError::NothingWaits(asset))
        } else {
            Ok(admitted)
        };
    };
    let session = remote::resume_session(remote, store).await?;
    let outcome = admit_entry(remote, session.clone(), ws, asset, &claim).await;
    let judged = match &outcome {
        Ok(_) => remote::judge_held_again(remote, session.clone(), ws, db).await,
        Err(_) => Ok(()),
    };
    remote::checkpoint(store, &session).await;
    admitted += outcome?;
    judged?;
    Ok(admitted)
}

/// Admit the late records of `claim`, an entry of the feed, with the chain the server has before it.
async fn admit_entry(
    remote: &RemoteConfig,
    session: Session,
    ws: &mut Workspace,
    asset: Uuid,
    claim: &Claim,
) -> Result<usize, LateError> {
    let refused = |why: String| LateError::Refused { asset, why };
    let source = remote::blob_source(remote, session);
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let record =
        ProvenanceRecord::decode(&claim.record).map_err(|error| refused(error.to_string()))?;
    let album_id = feed_asset_uuid(&claim.album)
        .ok_or_else(|| refused("the album's id is not a UUID".to_owned()))?;
    let unwalked = |error: HistoryError| match error {
        HistoryError::Fetch { source, .. } => LateError::Fetch {
            asset,
            what: "earlier records",
            source,
        },
        error => refused(error.to_string()),
    };
    let history = fetch_history(&fetcher, &source, &claim.record)
        .await
        .map_err(unwalked)?;
    let sources = history_sources(&claim.record, &history).map_err(unwalked)?;
    let address = sources.metadata_blob_hash.to_hex();
    let metadata = fetcher
        .fetch_unsized(&source, &address, MAX_METADATA_BLOB_BYTES)
        .await
        .map_err(|source| LateError::Fetch {
            asset,
            what: "metadata",
            source,
        })?;
    let head = RemoteHead {
        album_id,
        manifest_cbor: &claim.record,
        metadata_blob: &metadata,
        original_ciphertext_hash: claim
            .original
            .unwrap_or(record.manifest.core.ciphertext_hash),
        local_chain_head: None,
    };
    match ws.admit_late_records(head, &history)? {
        LateAdmission::Admitted(records) => Ok(records),
        // Another device admitted it, or its keys came: judging it again settles it.
        LateAdmission::NothingLate => Ok(0),
        LateAdmission::Refused(SyncApplyOutcome::Quarantined(QuarantineReason::NewerVersion(
            newer,
        ))) => Err(refused(newer.to_string())),
        LateAdmission::Refused(outcome) => Err(refused(format!("{outcome:?}"))),
    }
}

/// Run `capsule album late`.
pub(super) async fn run(args: &AlbumArgs, admits: Option<Uuid>) -> eyre::Result<()> {
    let mut ws = super::open(args)?;
    let db = init_sqlite().await?;
    let Some(asset) = admits else {
        let photos = list(&ws, &db).await?;
        if args.json {
            return print_json(&Done(serde_json::json!({ "late": photos })));
        }
        show(&photos);
        return Ok(());
    };
    let records = admit(
        &RemoteConfig::from_env(),
        &session_store()?,
        &mut ws,
        &db,
        asset,
    )
    .await
    .map_err(|error| failed(&error, describe(&error)))?;
    if args.json {
        return print_json(&Done(serde_json::json!({
            "asset_id": asset,
            "admitted": records,
        })));
    }
    println!(
        "{}",
        format!("{asset}: {records} change(s) admitted").green()
    );
    println!("Run `capsule sync --library` to bring in what a sync held back.");
    Ok(())
}

fn describe(error: &LateError) -> String {
    match error {
        LateError::Remote(error) => describe_remote_error(error),
        error => error.to_string(),
    }
}

/// Print `photos` for a person.
fn show(photos: &[LatePhoto]) {
    if photos.is_empty() {
        println!("No change waits for you.");
        return;
    }
    for photo in photos {
        let album = photo.album.as_deref().unwrap_or("an unknown album");
        let place = if photo.in_library {
            "in the library"
        } else {
            "held back by the sync"
        };
        println!("{}  {album}, {place}", photo.asset_id);
        for record in &photo.records {
            println!(
                "  {:?} signed by device {}, which gives the time as {}",
                record.action, record.device_id, record.signed_at
            );
        }
    }
    println!();
    println!(
        "These changes came after their album had moved on to new keys, so a device that was taken \
         off the account could have made them later. If you know them, admit a photo with \
         `capsule album late --admit <ASSET_ID>`."
    );
}
