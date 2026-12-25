//! Client re-announce: restoring an index row from a signed manifest a client still holds (#781).
//!
//! # Why it exists
//!
//! [Server Filesystem § Sync Epoch and Client Re-Announce] is the contract. An index rebuild that
//! cannot replay part of an owner's ledger (a chain break, a lost tail) leaves rows missing and
//! moves the owner's sync epoch. Every client then resyncs from zero, and what it holds that the
//! feed no longer lists it **re-announces**: it sends the signed manifest, and nothing else. The
//! bytes the manifest names are usually still in the blob store, since a rebuild loses rows, not
//! blobs; when they are, the row comes back without a byte being uploaded again.
//!
//! # What a manifest has to pass
//!
//! The same write authority an upload's envelope passes, decided against durable state now:
//!
//! - it decodes through the server's one manifest parser ([`manifest::parse_valid`]);
//! - `created_by_user` is the caller, so a re-announced manifest can only restore what the
//!   caller's own devices signed;
//! - the caller may write to the manifest's album, and the manifest carries the album's pin
//!   (invariant 6);
//! - `created_by_device` is listed and unrevoked in the caller's directory in force now, because
//!   now is when the server receives it (invariant 7). A manifest a since-revoked device signed is
//!   refused: nothing it carries proves which came first.
//!
//! The clock-drift check (invariant 8) is deliberately not run: a manifest being re-announced is
//! old by definition. Device signatures are not checked either, although an upload's are: every
//! client runs `verify_asset` on what the feed serves. The exception is a checkpoint in the walked
//! chain, which has to carry the device signature of the account that signed the `create`
//! ([`checkpoint::is_signed`]), because it makes the server let go of records.
//!
//! # What is restored
//!
//! The row the chain head implies: the head as its provenance blob, the metadata blob of the
//! most recent manifest that names one, and the original every manifest names. The head is
//! walked back through the store, one `prior_provenance_hash` at a time, to the asset's `create`:
//! every manifest before the head is the row's superseded chain, which the scrub walks
//! back to the `create` and the collector counts as referenced, so a partial chain would read as
//! broken and lose its older manifests to collection. What a checkpoint replaced is in the chain too
//! as far as the store still has it, because nothing tells whether the lost row had let go of it.
//! Every other blob, the chain's manifests included,
//! must be in the store, or the answer names what is missing and nothing is written: the client
//! re-uploads through the transfer protocol.
//!
//! # A held delete is re-announced (EP10)
//!
//! A rebuild that lost a delete brings the asset back, and only a client holding the delete
//! knows. So a head that is a deletion restores its row as a tombstone under the retention floor
//! it signed, with whichever of its metadata and original the store still holds: a delete is
//! never refused for bytes it makes nobody need.
//!
//! # Nobody is taken at a record's word
//!
//! The server knows who sent the head and nothing of who signed the records under it: a manifest is
//! in the store before the index judges it, so a writer can leave one there that names anybody. So
//! only the caller is taken for the signer of a record, and a delete that names somebody else
//! decides no window (`terms_of`). For the same reason a restored row has no creator on record
//! unless its `create` names the album's owner, who decides anyway (`creator_of`).
//!
//! # A hold comes back with its row
//!
//! What the owner's moderation record still holds is restored held: a rebuild must not serve a
//! photo that was taken down.
//!
//! # A row that is behind is advanced
//!
//! The index may hold the row at an earlier record of the same chain. When the walk back from
//! the announced head meets the row's head, the records after it are applied in order as the
//! lifecycle writes they are, each through [`AssetIndex::apply_op_under`] and ledgered as the
//! ops route ledgers one. A row whose head the walk does not meet holds something this chain
//! does not descend from and is left alone, unless a checkpoint in the chain replaced it. A `replace` is an upload, so a stretch holding one is
//! answered as missing that manifest.
//!
//! [`AssetIndex::apply_op_under`]: crate::index::AssetIndex::apply_op_under
//!
//! Derivatives are not restored: an asset manifest does not name them. The next push re-attaches
//! them from the feed's truth.
//!
//! # Ledgered like a finalization
//!
//! A restored row that no ledger entry names would be lost again by the next rebuild. So the
//! restore appends what a finalization appends, in the same order: custody entries for every
//! provenance blob from the `create` through the manifest naming the metadata, oldest first, and
//! for the metadata and original blobs, and one lifecycle entry per manifest after the one
//! that named the metadata, all **before** the index is touched; then the entry resolving them
//! with the sequence number the restore minted. A rebuild replays them into the same row.
//!
//! [Server Filesystem § Sync Epoch and Client Re-Announce]: https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/content/docs/design/filesystem/server.md#sync-epoch-and-client-re-announce

use std::collections::BTreeMap;

use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::provenance::{Action, AssetManifest, ManifestCore};
use capsule_i18n::error_codes;
use jiff::Timestamp;
use uuid::Uuid;

use crate::attestation::AttestationContext;
use crate::blob::ContentAddress;
use crate::index::authority::WritePrecondition;
use crate::index::{
    AssetRow, AssetState, BlobRef, DeleteTerms, FeedPosition, LifecycleOp, NamedBlobs, OpAction,
    OpBlob, OpOutcome, RestoreOutcome, restore_window_closed,
};
use crate::ledger::{LedgerEvent, OwnerLedger, manifest};
use crate::moderation::{ModerationStore, standing_holds};
use crate::quota::{QuotaLimits, QuotaStore};
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, UserId};
use crate::upload::checkpoint::{self, Verdict};
use crate::upload::{AlbumWriteAccess, UploadContext};

/// The most manifests one request may re-announce.
///
/// A manifest is a few kilobytes and the route's body cap is a mebibyte, so the cap would refuse
/// a batch well before this in practice; the count bounds the server work one request buys.
pub const MAX_REANNOUNCE_BATCH: usize = 64;

/// The longest chain a head is walked back through to its `create`.
///
/// Each step is one manifest read from the store, a few kilobytes. An asset gathers one manifest
/// per edit, derivative and trash move, so a real chain is far shorter; a longer one is answered
/// as malformed rather than read without bound.
pub const MAX_CHAIN_WALK: usize = 256;

/// The most replaced records a lost row's checkpoints may name together, each looked up in the store.
///
/// A client makes a checkpoint of a little more than 64 records, so the longest chain the walk takes
/// names about half as many.
const MAX_REPLACED_LOOKUPS: usize = 32_768;

/// Why a re-announced manifest was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not a manifest this server can use: undecodable, structurally invalid, from a newer
    /// client, or a chain that does not walk back to a metadata-bearing manifest.
    Malformed,
    /// The caller may not restore it: another account signed it, the caller cannot write to its
    /// album, its pin is not the album's, its device is not in the caller's directory, or the
    /// asset id is filed under another album or owner.
    ///
    /// One answer for all of them, as the upload gate's `403` is: telling a caller which applied
    /// would make the route an oracle for albums and asset ids it cannot otherwise see.
    Denied,
}

impl Refusal {
    /// The stable catalog code the client localizes.
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => error_codes::SYNC_REANNOUNCE_MALFORMED,
            Self::Denied => error_codes::SYNC_REANNOUNCE_DENIED,
        }
    }
}

/// What re-announcing one manifest did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The index lacked the row, or held it behind this head, and now holds it at `sync_seq`.
    Restored {
        /// The asset.
        asset: AssetId,
        /// The position the restored row was published at, when the read after the restore
        /// could see it.
        sync_seq: Option<u64>,
    },
    /// The index already holds the row. Nothing was written.
    AlreadyIndexed {
        /// The asset.
        asset: AssetId,
    },
    /// The store lacks blobs the row needs, named here. Nothing was written: the client
    /// re-uploads through the transfer protocol.
    MissingBlobs {
        /// The asset.
        asset: AssetId,
        /// What the store does not hold.
        missing: Vec<ContentAddress>,
    },
    /// Refused. Nothing was written.
    Refused {
        /// The asset, when the manifest decoded far enough to name one.
        asset: Option<AssetId>,
        /// Why.
        refusal: Refusal,
    },
}

/// A collaborator could not answer, so the manifest was neither restored nor refused.
#[derive(Debug, thiserror::Error)]
#[error("re-announce could not be decided: {0}")]
pub struct Unavailable(pub String);

/// The collaborators a re-announce reads and writes.
#[derive(Clone, Copy)]
pub struct Reannounce<'a> {
    /// The index, the blob store, the write authority and the clock.
    pub upload: &'a UploadContext,
    /// The owner ledger and the key that signs its entries.
    pub attestation: &'a AttestationContext,
    /// Quota attribution for the restored blobs.
    pub quotas: &'a dyn QuotaStore,
    /// The moderation record, which says what is still held.
    pub moderation: &'a dyn ModerationStore,
    /// When the owner ledgers first recorded each restore, read once for one request.
    pub received: &'a FirstReceived,
}

/// When each owner's ledger first recorded each `trash-restore`, by its asset and record.
///
/// Reading a ledger takes its owner's lock and decodes all of it, so one request reads each at most
/// once, however many late restores it announces. What the request itself appends since is received
/// now, which is what a restore without an entry is judged by.
#[derive(Debug, Default)]
pub struct FirstReceived(tokio::sync::Mutex<BTreeMap<OwnerId, ReceivedRestores>>);

type ReceivedRestores = BTreeMap<(String, Hash32), Timestamp>;

impl FirstReceived {
    async fn of(
        &self,
        ledger: &dyn OwnerLedger,
        owner: &OwnerId,
        asset: &AssetId,
        hash: Hash32,
    ) -> Result<Option<Timestamp>, Unavailable> {
        let mut read = self.0.lock().await;
        if !read.contains_key(owner) {
            let scan = ledger
                .scan(owner)
                .await
                .map_err(|error| Unavailable(format!("read the owner ledger: {error}")))?;
            let mut restores = ReceivedRestores::new();
            for entry in scan.entries {
                let LedgerEvent::Lifecycle {
                    asset_id,
                    action,
                    manifest_hash: Some(hash),
                    ..
                } = entry.core.event
                else {
                    continue;
                };
                if action != OpAction::TrashRestore.as_str() {
                    continue;
                }
                let Ok(at) = entry.core.recorded_at.parse::<Timestamp>() else {
                    continue;
                };
                let first = restores.entry((asset_id, hash)).or_insert(at);
                *first = at.min(*first);
            }
            tracing::debug!(%owner, restores = restores.len(), "read when an owner's restores were received");
            read.insert(owner.clone(), restores);
        }
        let key = (asset.as_str().to_owned(), hash);
        Ok(read
            .get(owner)
            .and_then(|restores| restores.get(&key).copied()))
    }
}

/// One manifest of the walked chain, newest first.
struct Walked {
    manifest: AssetManifest,
    /// The SHA-256 of the record's bytes, which is its content address and the next record's
    /// `prior_provenance_hash`.
    hash: Hash32,
    address: ContentAddress,
}

impl Walked {
    /// Whether the record puts the asset in the trash or takes it out.
    fn trashes(&self) -> bool {
        matches!(
            self.manifest.core.action,
            Action::Delete | Action::TrashRestore
        )
    }
}

/// A refusal, logged with the reason the wire does not carry.
fn refuse(asset: Option<&AssetId>, refusal: Refusal, reason: &'static str) -> Answer {
    tracing::info!(asset = ?asset.map(AssetId::as_str), ?refusal, reason, "a re-announced manifest was refused");
    Answer::Refused {
        asset: asset.cloned(),
        refusal,
    }
}

/// The content address of a SHA-256 digest: equal today, and computed the way finalization
/// computes it rather than assumed.
fn address_of(hash: Hash32) -> Result<ContentAddress, Unavailable> {
    ContentAddress::parse(&hash.to_hex())
        .map_err(|error| Unavailable(format!("a digest is not an address: {error}")))
}

/// Re-announce `bytes`, the exact provenance record a client holds as an asset's chain head, on
/// behalf of `caller`.
///
/// # Errors
///
/// [`Unavailable`] when the index, the store, the authority or the ledger could not answer.
/// Everything the manifest itself decides is an [`Answer`].
#[tracing::instrument(skip(context, bytes), fields(caller = %caller, size = bytes.len()))]
pub async fn reannounce(
    context: Reannounce<'_>,
    caller: &UserId,
    bytes: &[u8],
) -> Result<Answer, Unavailable> {
    let head = match manifest::parse_valid(bytes) {
        Ok(head) => head,
        Err(fault) => {
            tracing::info!(
                fault = fault.as_str(),
                "a re-announced record is not a usable manifest"
            );
            return Ok(Answer::Refused {
                asset: None,
                refusal: Refusal::Malformed,
            });
        }
    };
    let asset = AssetId::new(head.core.file_id.to_string());
    let album = AlbumId::new(head.core.album_id.to_string());

    if Uuid::parse_str(caller.as_str()).ok() != Some(head.core.created_by_user) {
        return Ok(refuse(
            Some(&asset),
            Refusal::Denied,
            "another account signed it",
        ));
    }
    let Some((authority, album_retention_secs)) =
        authorize(context.upload, caller, &album, &head, &asset).await?
    else {
        return Ok(refuse(Some(&asset), Refusal::Denied, "no write authority"));
    };
    let owner = authority.owner.clone();

    let head_hash = hash_bytes(bytes);
    if let Some(row) = context
        .upload
        .index()
        .read(&asset)
        .await
        .map_err(|error| Unavailable(format!("read the asset row: {error}")))?
    {
        if row.chain_head != Some(head_hash) && row.owner_id == owner && row.album_id == album {
            return advance(context, &authority, album_retention_secs, &row, head, bytes).await;
        }
        return Ok(held(&row, &owner, &album, asset));
    }

    let chain = match walk(context.upload, &owner, &album, head, head_hash).await? {
        Ok(chain) => chain,
        Err(Walk::Missing(address)) => {
            tracing::info!(%asset, %address, "a manifest the head chains onto is not in the store");
            return Ok(Answer::MissingBlobs {
                asset,
                missing: vec![address],
            });
        }
        Err(Walk::Malformed(reason)) => {
            return Ok(refuse(Some(&asset), Refusal::Malformed, reason));
        }
    };

    let replaced = match still_stored(context.upload, &owner, &album, &asset, &chain).await? {
        Ok(replaced) => replaced,
        Err(reason) => return Ok(refuse(Some(&asset), Refusal::Malformed, reason)),
    };
    if chain.head().manifest.core.action == Action::Delete {
        store_manifest(context.upload, &chain.head().address, bytes).await?;
    }
    let mut restore = match assemble(
        context.upload,
        &authority,
        album_retention_secs,
        &asset,
        &chain,
        &replaced,
    )
    .await?
    {
        Ok(restore) => restore,
        Err(missing) => {
            tracing::info!(%asset, missing = missing.len(), "a re-announced manifest names blobs the store lacks");
            return Ok(Answer::MissingBlobs { asset, missing });
        }
    };
    let holds = standing_holds(context.moderation, &owner)
        .await
        .map_err(|error| Unavailable(format!("read the moderation record: {error}")))?;
    restore.row.hold = holds.get(&asset).copied();
    if let Some(hold) = restore.row.hold {
        tracing::warn!(%asset, %owner, hold = hold.as_str(), "a re-announced asset is still held by its owner's moderation record; restored held");
    }

    commit(
        context,
        &authority,
        album_retention_secs,
        &asset,
        &chain,
        restore,
    )
    .await
}

/// Invariants 6 and 7 for the caller: the authority the restore's transaction decides again,
/// which names the namespace the row files under, and how long the album keeps a deleted asset.
///
/// `None` is a refusal.
async fn authorize(
    upload: &UploadContext,
    caller: &UserId,
    album: &AlbumId,
    head: &AssetManifest,
    asset: &AssetId,
) -> Result<Option<(WritePrecondition, u64)>, Unavailable> {
    let access = upload
        .authority()
        .album_write_access(caller, album)
        .await
        .map_err(|error| Unavailable(error.to_string()))?;
    let AlbumWriteAccess::Writable {
        owner_id,
        protocol_pin,
        retention_secs,
        ..
    } = access
    else {
        tracing::debug!(%asset, %album, "the caller may not write to the manifest's album");
        return Ok(None);
    };
    if head.core.protocol_version != protocol_pin {
        tracing::debug!(%asset, %album, "the manifest's pin is not the album's");
        return Ok(None);
    }
    let signer = upload
        .authority()
        .device_in_force(caller, head.core.created_by_device)
        .await
        .map_err(|error| Unavailable(error.to_string()))?;
    let authority = signer.map(|signer| WritePrecondition {
        uploader: caller.clone(),
        device: signer.device(),
        album: album.clone(),
        owner: owner_id,
        protocol_pin,
        owners_delete: false,
    });
    Ok(authority.map(|authority| (authority, retention_secs)))
}

/// The answer for an asset the index already holds.
fn held(row: &AssetRow, owner: &OwnerId, album: &AlbumId, asset: AssetId) -> Answer {
    if &row.owner_id == owner && &row.album_id == album {
        tracing::debug!(%asset, "a re-announced asset is already indexed");
        Answer::AlreadyIndexed { asset }
    } else {
        // Somebody else's row under the same id, or another album's: the same answer a guessed
        // id gets, so the route says nothing about a row the caller cannot see.
        refuse(
            Some(&asset),
            Refusal::Denied,
            "the asset id is filed elsewhere",
        )
    }
}

/// Why a chain could not be walked.
enum Walk {
    /// A manifest the chain needs is not one this caller's asset has here: the store lacks it, or
    /// holds something else at its address, or files it under somebody else. One answer for all of
    /// them, because the address is only what the caller wrote down.
    Missing(ContentAddress),
    /// The chain is not one a client could have written.
    Malformed(&'static str),
}

/// A walked chain: newest first, from the head the client sent back to the asset's `create`.
struct Chain {
    walked: Vec<Walked>,
    /// The index in `walked` of the newest manifest that names a metadata blob.
    base: usize,
    /// The metadata blob that manifest names.
    metadata: Hash32,
}

impl Chain {
    /// The chain head: the manifest the client sent.
    fn head(&self) -> &Walked {
        &self.walked[0]
    }

    /// The manifest the asset was made under.
    fn create(&self) -> &Walked {
        &self.walked[self.walked.len() - 1]
    }

    /// The newest manifest naming a metadata blob.
    fn base(&self) -> &Walked {
        &self.walked[self.base]
    }

    /// The manifests the restore ledgers as lifecycle ops, oldest first: every one after the base,
    /// and every delete and restore, which decide whether the asset is in the trash wherever in the
    /// chain they are.
    fn ops(&self) -> impl Iterator<Item = &Walked> {
        let after_base = |at: usize| at < self.base;
        let walked = self.walked.iter().enumerate().rev();
        walked
            .filter(move |(at, walked)| after_base(*at) || walked.trashes())
            .map(|(_, walked)| walked)
    }
}

/// Walk back from the head to the asset's `create`, noting the newest manifest that names a
/// metadata blob on the way.
///
/// A checkpoint is walked past the records it stands for, once its owner's signature is checked.
///
/// To the `create` and not only to the metadata: every manifest before the head is the row's
/// superseded chain, which the scrub walks back to a `create` and the collector
/// counts as referenced. A row restored with only part of it would read as a broken chain, and
/// the manifests left out would be collected as orphans.
///
/// A predecessor's address is the caller's word, so the walk says of one only that this asset has
/// no manifest there, never whether the store holds something else ([`Walk::Missing`]).
async fn walk(
    upload: &UploadContext,
    owner: &OwnerId,
    album: &AlbumId,
    head: AssetManifest,
    head_hash: Hash32,
) -> Result<Result<Chain, Walk>, Unavailable> {
    let file_id = head.core.file_id;
    let mut walked = vec![Walked {
        address: address_of(head_hash)?,
        hash: head_hash,
        manifest: head,
    }];
    let mut base: Option<(usize, Hash32)> = None;
    loop {
        let at = walked.len() - 1;
        let current = &walked[at].manifest;
        if base.is_none()
            && let Some(metadata) = current.core.metadata_blob_hash
        {
            base = Some((at, metadata));
        }
        if current.core.action.is_create() {
            // `structural_ok` holds a create to naming its metadata, so the base is set.
            let Some((base, metadata)) = base else {
                return Ok(Err(Walk::Malformed("a create names no metadata")));
            };
            let owner = current.core.created_by_user;
            for later in &walked {
                if later.manifest.core.checkpoint.is_none() {
                    continue;
                }
                let signed = later.manifest.core.created_by_user == owner
                    && checkpoint::is_signed(upload, &later.manifest)
                        .await
                        .map_err(|error| Unavailable(error.to_string()))?;
                if !signed {
                    return Ok(Err(Walk::Malformed("the owner did not sign a checkpoint")));
                }
            }
            return Ok(Ok(Chain {
                walked,
                base,
                metadata,
            }));
        }
        if walked.len() > MAX_CHAIN_WALK {
            return Ok(Err(Walk::Malformed("the chain is longer than the walk")));
        }
        // `structural_ok` holds every manifest here to "a predecessor iff not a create".
        let Some(prior) = current.core.kept_prior() else {
            return Ok(Err(Walk::Malformed("a non-create names no predecessor")));
        };
        let address = address_of(prior)?;
        if filed_elsewhere(upload, owner, album, &address).await? {
            return Ok(Err(Walk::Missing(address)));
        }
        let parsed = manifest::read(upload.blobs(), &address)
            .await
            .map_err(|error| Unavailable(format!("read a prior manifest: {error}")))?;
        let previous = match parsed {
            None => return Ok(Err(Walk::Missing(address))),
            Some(Err(fault)) => {
                tracing::debug!(%address, fault = fault.as_str(), "a prior manifest is not usable");
                return Ok(Err(Walk::Missing(address)));
            }
            Some(Ok(previous)) => previous,
        };
        if manifest::check_structure(&previous).is_err() || previous.core.file_id != file_id {
            tracing::debug!(%address, "a prior manifest is not one of this asset");
            return Ok(Err(Walk::Missing(address)));
        }
        walked.push(Walked {
            manifest: previous,
            hash: prior,
            address,
        });
    }
}

/// The records the checkpoints of a walked chain replaced that the store still has, oldest first,
/// under the index in `walked` of the checkpoint; or why the chain is refused.
///
/// The row is lost, and with it whether the index had let go of them or a hold kept them, so the
/// restored row names every one. None is asked of the client.
async fn still_stored(
    upload: &UploadContext,
    owner: &OwnerId,
    album: &AlbumId,
    asset: &AssetId,
    chain: &Chain,
) -> Result<Result<BTreeMap<usize, Vec<ContentAddress>>, &'static str>, Unavailable> {
    let checkpoints = || {
        chain.walked.iter().enumerate().filter_map(|(at, walked)| {
            let checkpoint = walked.manifest.core.checkpoint.as_ref()?;
            Some((at, checkpoint))
        })
    };
    if checkpoints()
        .map(|(_, checkpoint)| checkpoint.replaced.len())
        .sum::<usize>()
        > MAX_REPLACED_LOOKUPS
    {
        return Ok(Err("its checkpoints replaced too many records"));
    }
    let mut found = BTreeMap::new();
    for (at, checkpoint) in checkpoints() {
        let run = checkpoint::run_without_a_row(upload, asset, checkpoint)
            .await
            .map_err(|error| Unavailable(error.to_string()))?;
        let Some(run) = run else {
            return Ok(Err("a checkpoint stands for an asset in the trash"));
        };
        let mut stored = Vec::new();
        for record in run {
            if record.manifest.is_some()
                && !filed_elsewhere(upload, owner, album, &record.address).await?
            {
                stored.push(record.address);
            }
        }
        tracing::debug!(%asset, stored = stored.len(), "looked up the records a checkpoint replaced");
        found.insert(at, stored);
    }
    Ok(Ok(found))
}

/// The row a walked chain implies, and the blobs it names, or what the store lacks.
struct Restore {
    row: AssetRow,
    /// The provenance blobs from the `create` through the metadata-bearing manifest, oldest
    /// first, then the metadata and original blobs, with the sizes the store reports: what the
    /// custody entries name. A delete or restore that is ledgered as the op it is has `None` at its
    /// place.
    custody: Vec<Option<BlobRef>>,
}

/// Assemble the row, after checking the store holds every blob it names.
async fn assemble(
    upload: &UploadContext,
    authority: &WritePrecondition,
    album_retention_secs: u64,
    asset: &AssetId,
    chain: &Chain,
    replaced: &BTreeMap<usize, Vec<ContentAddress>>,
) -> Result<Result<Restore, Vec<ContentAddress>>, Unavailable> {
    let (owner, album) = (&authority.owner, &authority.album);
    let head = chain.head();
    // The provenance records from `walked[newest]` back to the `create`, oldest first, each
    // checkpoint after what the store still has of its run, each with the walked record it is.
    let records = |newest: usize| {
        (newest..chain.walked.len()).rev().flat_map(|at| {
            let run = replaced.get(&at).into_iter().flatten();
            let walked = &chain.walked[at];
            run.map(|address| (address, None))
                .chain([(&walked.address, Some(walked))])
        })
    };
    let metadata = address_of(chain.metadata)?;
    let original = address_of(head.manifest.core.ciphertext_hash)?;
    let wanted: Vec<&ContentAddress> = records(0)
        .map(|(address, _)| address)
        .chain([&metadata, &original])
        .collect();
    // A tombstone needs none of the bytes its live asset did.
    let now = upload.clock().now();
    let created_by = creator_of(chain, owner);
    let retention = deadline_after(
        chain,
        authority,
        album_retention_secs,
        created_by.as_ref(),
        now,
    );
    let deleted = retention.is_some();
    let mut missing = Vec::new();
    let mut sizes = BTreeMap::new();
    for address in wanted {
        if sizes.contains_key(address) || missing.contains(address) {
            continue;
        }
        let stat = if filed_elsewhere(upload, owner, album, address).await? {
            None
        } else {
            upload
                .blobs()
                .claim(address)
                .await
                .map_err(|error| Unavailable(format!("stat a named blob: {error}")))?
        };
        match stat {
            Some(stat) => {
                sizes.insert(address.clone(), stat.size);
            }
            None if deleted && [&metadata, &original].contains(&address) => {
                tracing::info!(%asset, %address, "a re-announced delete names bytes the store no longer holds");
            }
            None => missing.push(address.clone()),
        }
    }
    if !missing.is_empty() {
        return Ok(Err(missing));
    }
    let blob = |role: BlobRole, address: &ContentAddress| BlobRef {
        role,
        address: address.clone(),
        size: sizes.get(address).copied().unwrap_or_default(),
    };

    let mut blobs = vec![
        blob(BlobRole::Provenance, &head.address),
        blob(BlobRole::Metadata, &metadata),
        blob(BlobRole::Original, &original),
    ];
    blobs.retain(|blob| sizes.contains_key(&blob.address));
    blobs.sort_by(|a, b| (a.role, a.address.as_str()).cmp(&(b.role, b.address.as_str())));
    let core = &head.manifest.core;
    let row = AssetRow {
        asset_id: asset.clone(),
        owner_id: owner.clone(),
        album_id: album.clone(),
        protocol_version: core.protocol_version.clone(),
        crypto_suite_id: core.crypto_suite_id,
        created_by,
        state: if deleted {
            AssetState::Tombstoned
        } else {
            AssetState::Visible
        },
        blobs,
        first_seq: None,
        sync_seq: None,
        album_first_seq: None,
        album_seq: None,
        chain_head: Some(head.hash),
        amk_version: u64::from(core.amk_version.0),
        named: Some(NamedBlobs {
            original: Some(original.clone()),
            metadata: Some(metadata.clone()),
        }),
        // Oldest first, and never the head itself, which is the row's provenance blob.
        superseded: records(0)
            .map(|(address, _)| address)
            .filter(|address| **address != head.address)
            .cloned()
            .collect(),
        hold: None,
        retention_until: retention.flatten(),
        created_at: now,
        updated_at: now,
    };
    Ok(Ok(Restore {
        row,
        custody: records(chain.base)
            .map(|(address, walked)| {
                let is_op = walked.is_some_and(Walked::trashes);
                (!is_op).then(|| blob(BlobRole::Provenance, address))
            })
            .chain(
                [
                    blob(BlobRole::Metadata, &metadata),
                    blob(BlobRole::Original, &original),
                ]
                .into_iter()
                .filter(|blob| sizes.contains_key(&blob.address))
                .map(Some),
            )
            .collect(),
    }))
}

/// Whether `address` is a blob of assets in other albums or of other owners, and of none in this
/// album.
///
/// A manifest names blobs by address, which anyone who has seen one can write down. The receipts
/// that would show who sent the bytes may be what the rebuild lost, so a re-announcement is held to
/// what the index still knows: bytes filed under somebody else are answered as bytes the store
/// lacks, and the client that really has them uploads them (#1785).
async fn filed_elsewhere(
    upload: &UploadContext,
    owner: &OwnerId,
    album: &AlbumId,
    address: &ContentAddress,
) -> Result<bool, Unavailable> {
    let references = upload
        .index()
        .find_references(address)
        .await
        .map_err(|error| Unavailable(format!("look up a named blob: {error}")))?;
    let elsewhere = !references.is_empty()
        && !references
            .iter()
            .any(|reference| &reference.owner_id == owner && &reference.album_id == album);
    if elsewhere {
        tracing::info!(%owner, %album, %address, "a re-announced manifest names a blob filed under another album");
    }
    Ok(elsewhere)
}

/// The end of the window a `delete` asks for, counted from `now`, when it signs a readable one.
/// Absent is never purged.
fn asked_until(delete: &ManifestCore, now: Timestamp) -> Option<Timestamp> {
    let asked = delete.retention_window()?;
    Some(crate::store::deadline(now, asked))
}

/// The deadline the deletes and restores of the chain leave on the asset, all received at `now`:
/// `None` when it ends live, as a rebuild of what [`commit`] ledgers finds it.
fn deadline_after(
    chain: &Chain,
    authority: &WritePrecondition,
    album_retention_secs: u64,
    created_by: Option<&UserId>,
    now: Timestamp,
) -> Option<Option<Timestamp>> {
    let mut running = None;
    for walked in chain.walked.iter().rev() {
        let core = &walked.manifest.core;
        match core.action {
            Action::Delete => {
                let terms = terms_of(authority, album_retention_secs, core);
                let asked = asked_until(core, now);
                let owner = &authority.owner;
                running = Some(terms.deadline(owner, created_by, running, asked, now));
            }
            Action::TrashRestore => running = None,
            // The restore may be among the records it stands for, and it is never of a trashed asset.
            _ if core.checkpoint.is_some() => running = None,
            _ => {}
        }
    }
    running
}

/// Who a lost asset is recorded as made by: the owner, when its `create` names them, and nobody
/// otherwise. Those bytes are all that is left to say it and any writer can put some in the store,
/// while the creator of an asset may shorten its window.
fn creator_of(chain: &Chain, owner: &OwnerId) -> Option<UserId> {
    let named = chain.create().manifest.core.created_by_user.to_string();
    (named == owner.as_str()).then(|| UserId::new(named))
}

/// What the window of a re-announced record is judged with. The caller is the one account the
/// server knows, so a record that names another is one whose deleter it did not identify, which can
/// only lengthen the window.
fn terms_of(
    authority: &WritePrecondition,
    album_retention_secs: u64,
    record: &ManifestCore,
) -> DeleteTerms {
    let signer = record.created_by_user.to_string();
    DeleteTerms {
        by: (signer == authority.uploader.as_str()).then(|| authority.uploader.clone()),
        album_retention_secs,
    }
}

/// Put the manifest the client sent at its address, as the ops route does: unreferenced bytes
/// are the collector's, so a later refusal leaves nothing a client can see.
async fn store_manifest(
    upload: &UploadContext,
    address: &ContentAddress,
    bytes: &[u8],
) -> Result<(), Unavailable> {
    upload
        .blobs()
        .put(address, bytes)
        .await
        .map(|_| ())
        .map_err(|error| Unavailable(format!("store a manifest: {error}")))
}

/// Bring a row up to the announced head by applying the records after the row's own.
async fn advance(
    context: Reannounce<'_>,
    authority: &WritePrecondition,
    album_retention_secs: u64,
    row: &AssetRow,
    head: AssetManifest,
    bytes: &[u8],
) -> Result<Answer, Unavailable> {
    let asset = row.asset_id.clone();
    let (owner, album) = (&authority.owner, &authority.album);
    let chain = match walk(context.upload, owner, album, head, hash_bytes(bytes)).await? {
        Ok(chain) => chain,
        Err(Walk::Missing(address)) => {
            return Ok(Answer::MissingBlobs {
                asset,
                missing: vec![address],
            });
        }
        Err(Walk::Malformed(reason)) => {
            return Ok(refuse(Some(&asset), Refusal::Malformed, reason));
        }
    };
    let Some(behind) = chain
        .walked
        .iter()
        .position(|walked| row.chain_head == Some(walked.hash))
        .or_else(|| {
            // The oldest record that says it follows the row's head: a checkpoint standing for it.
            let head = row.chain_head?;
            let next = chain
                .walked
                .iter()
                .rposition(|walked| walked.manifest.core.follows(&head))?;
            Some(next + 1)
        })
    else {
        tracing::info!(%asset, "the row's head is not in the announced chain; left as it is");
        return Ok(Answer::AlreadyIndexed { asset });
    };

    // Everything that could stop the stretch half-way for a reason the client can act on is
    // asked before the first record is applied.
    let stretch: Vec<&Walked> = chain.walked[..behind].iter().rev().collect();
    let mut ops = Vec::with_capacity(stretch.len());
    for walked in stretch {
        let core = &walked.manifest.core;
        let action = match core.action {
            Action::Delete => OpAction::Delete,
            Action::TrashRestore => OpAction::TrashRestore,
            Action::MetadataUpdate => OpAction::MetadataUpdate,
            Action::DerivativeAdd | Action::DerivativeReplace => OpAction::Derivative,
            Action::Create | Action::Replace => {
                return Ok(Answer::MissingBlobs {
                    asset,
                    missing: vec![walked.address.clone()],
                });
            }
        };
        let metadata = match core.metadata_blob_hash {
            Some(hash) if action == OpAction::MetadataUpdate => {
                let address = address_of(hash)?;
                let elsewhere =
                    filed_elsewhere(context.upload, &authority.owner, &authority.album, &address)
                        .await?;
                let stat = if elsewhere {
                    None
                } else {
                    let stat = context.upload.blobs().claim(&address).await;
                    stat.map_err(|error| Unavailable(format!("stat a metadata blob: {error}")))?
                };
                match stat {
                    Some(stat) => Some(OpBlob {
                        address,
                        size: stat.size,
                    }),
                    None => {
                        return Ok(Answer::MissingBlobs {
                            asset,
                            missing: vec![address],
                        });
                    }
                }
            }
            _ => None,
        };
        ops.push((walked, action, metadata));
    }

    store_manifest(context.upload, &chain.head().address, bytes).await?;
    let ledger = context.attestation.ledger();
    let signer = context.attestation.signer();
    let mut position = row.position();
    let mut row = row.clone();
    for (walked, action, metadata) in ops {
        let core = &walked.manifest.core;
        let terms = terms_of(authority, album_retention_secs, core);
        let event = |position: Option<FeedPosition>| LedgerEvent::Lifecycle {
            terms: (action == OpAction::Delete).then(|| terms.clone()),
            asset_id: asset.as_str().to_owned(),
            action: action.as_str().to_owned(),
            manifest_hash: Some(walked.hash),
            sync_seq: position.map(|position| position.owner),
            album_seq: position.map(|position| position.album),
        };
        let releases = match &core.checkpoint {
            None => None,
            Some(checkpoint) => {
                match checkpoint::judge(context.upload, &row, &walked.manifest, checkpoint)
                    .await
                    .map_err(|error| Unavailable(error.to_string()))?
                {
                    Verdict::Releases(released) => Some(released),
                    Verdict::Stale => return Ok(Answer::AlreadyIndexed { asset }),
                    Verdict::Refused(reason) => {
                        return Ok(refuse(Some(&asset), Refusal::Malformed, reason));
                    }
                }
            }
        };
        let now = context.upload.clock().now();
        let closed = restore_window_closed(row.state, row.retention_until, false, now).is_some();
        let accepted = if action == OpAction::TrashRestore && closed {
            first_received(context, &authority.owner, &asset, walked.hash, now).await?
        } else {
            now
        };
        let size = context
            .upload
            .blobs()
            .claim(&walked.address)
            .await
            .map_err(|error| Unavailable(format!("claim a manifest: {error}")))?
            .map_or(0, |stat| stat.size);
        ledger
            .append(&authority.owner, event(None), now, signer)
            .await
            .map_err(|error| Unavailable(format!("ledger a lifecycle op: {error}")))?;
        let op = LifecycleOp {
            asset_id: asset.clone(),
            owner_id: authority.owner.clone(),
            album_id: authority.album.clone(),
            action,
            manifest_hash: walked.hash,
            prior_provenance_hash: core.prior_provenance_hash,
            amk_version: u64::from(core.amk_version.0),
            provenance: OpBlob {
                address: walked.address.clone(),
                size,
            },
            metadata,
            original: None,
            releases,
            retention_until: asked_until(core, now),
            terms: terms.clone(),
            at: accepted,
        };
        let outcome = context
            .upload
            .index()
            .apply_op_under(op, authority)
            .await
            .map_err(|error| Unavailable(format!("apply a re-announced record: {error}")))?;
        position = match &outcome {
            OpOutcome::Applied { row: applied, .. } => {
                row = (**applied).clone();
                applied.position()
            }
            OpOutcome::Replayed {
                sync_seq,
                album_seq,
            } => Some(FeedPosition {
                owner: *sync_seq,
                album: *album_seq,
            }),
            // Another write moved the row: whoever made it holds a newer record.
            OpOutcome::StaleChain { .. } => return Ok(Answer::AlreadyIndexed { asset }),
            OpOutcome::AmkRegressed { .. }
            | OpOutcome::RetentionElapsed { .. }
            | OpOutcome::Unauthorized(_)
            | OpOutcome::NotFound => {
                tracing::info!(%asset, ?outcome, "a re-announced record was refused by the index");
                return Ok(refuse(
                    Some(&asset),
                    Refusal::Denied,
                    "the index refused it",
                ));
            }
        };
        append_best_effort(context, &authority.owner, event(position)).await;
    }
    tracing::info!(%asset, behind, ?position, "advanced an index row to a re-announced head");
    let owns = authority.uploader.as_str() == authority.owner.as_str();
    Ok(Answer::Restored {
        asset,
        sync_seq: position.map(|position| position.told_to(owns)),
    })
}

/// When this server first received the record `hash`, as the owner's ledger has it, or `now` when it
/// holds no entry of it.
///
/// An index that came back from a backup may lack a restore its ledger holds. The delete's window is
/// judged by that entry's time, because the restore was in time then. The time its device signed
/// proves nothing: a slow clock would open a window that has closed.
async fn first_received(
    context: Reannounce<'_>,
    owner: &OwnerId,
    asset: &AssetId,
    hash: Hash32,
    now: Timestamp,
) -> Result<Timestamp, Unavailable> {
    let ledger = context.attestation.ledger();
    let received = context.received.of(ledger, owner, asset, hash).await?;
    tracing::info!(%asset, ?received, "a restore came back after the window of its delete");
    Ok(received.map_or(now, |received| received.min(now)))
}

/// The lifecycle token a manifest replayed as an op is ledgered under, as the ops route ledgers it.
fn op_token(action: Action) -> Option<&'static str> {
    match action {
        Action::DerivativeAdd | Action::DerivativeReplace => Some(OpAction::Derivative.as_str()),
        Action::Delete => Some(OpAction::Delete.as_str()),
        Action::TrashRestore => Some(OpAction::TrashRestore.as_str()),
        // These name a metadata blob, so none is after the base.
        Action::Create | Action::Replace | Action::MetadataUpdate => None,
    }
}

/// Ledger, restore, resolve, attribute.
async fn commit(
    context: Reannounce<'_>,
    authority: &WritePrecondition,
    album_retention_secs: u64,
    asset: &AssetId,
    chain: &Chain,
    restore: Restore,
) -> Result<Answer, Unavailable> {
    let (caller, owner, album) = (&authority.uploader, &authority.owner, &authority.album);
    let ledger = context.attestation.ledger();
    let signer = context.attestation.signer();
    let clock = context.upload.clock();
    // The id pairing the custody entries with what resolves them: a fresh UUIDv7 in the upload
    // id space no session ever holds, as an adoption's is.
    let reannounce_id = Uuid::now_v7().to_string();
    let received_at = clock.now().to_string();
    let base = chain.base();
    let append = async |event: LedgerEvent, at: Timestamp| {
        let kind = event.kind();
        let appended = ledger.append(owner, event, at, signer).await;
        appended
            .map(|_| ())
            .map_err(|error| Unavailable(format!("ledger a {kind} entry: {error}")))
    };

    // Before the index is touched: a row never exists without the entries a rebuild needs. The
    // provenance entries run from the `create` to the base, oldest first, so a replay supersedes
    // each with the next as the live index did. A delete or restore among them is ledgered as the
    // op it is, at its place, and every op at the instant the row was judged at, which is what a
    // rebuild counts a window from.
    let judged_at = restore.row.updated_at;
    let mut ops = lifecycle_events(chain, authority, album_retention_secs, None).into_iter();
    for blob in &restore.custody {
        let Some(blob) = blob else {
            let event = ops.next().expect("a delete or restore is an op");
            append(event, judged_at).await?;
            continue;
        };
        let content_hash = Hash32::from_hex(blob.address.as_str())
            .map_err(|_| Unavailable("a content address is not a digest".to_owned()))?;
        let event = LedgerEvent::Custody {
            upload_id: reannounce_id.clone(),
            asset_id: asset.as_str().to_owned(),
            blob_role: blob.role.as_str().to_owned(),
            content_hash,
            size: blob.size,
            manifest_sha256: (blob.role == BlobRole::Provenance).then_some(content_hash),
            upload_user_id: caller.as_str().to_owned(),
            uploader_device: Some(base.manifest.core.created_by_device.to_string()),
            received_at: received_at.clone(),
            reannounced: true,
        };
        append(event, clock.now()).await?;
    }
    for event in ops {
        append(event, judged_at).await?;
    }

    let outcome = context
        .upload
        .index()
        .restore_under(restore.row.clone(), authority)
        .await
        .map_err(|error| Unavailable(format!("restore the row: {error}")))?;
    if let RestoreOutcome::Unauthorized(fault) = outcome {
        append_best_effort(
            context,
            owner,
            LedgerEvent::Refused {
                upload_id: reannounce_id,
                asset_id: asset.as_str().to_owned(),
                reason: "the write's authority no longer holds".to_owned(),
            },
        )
        .await;
        tracing::info!(%asset, ?fault, "a re-announce was refused inside its index transaction");
        return Ok(refuse(Some(asset), Refusal::Denied, "no write authority"));
    }
    if let RestoreOutcome::Present(existing) = outcome {
        // A finalization or another device's re-announce landed between the read and the
        // restore. The custody entries are resolved as refused, so a rebuild does not replay
        // them over the row that won.
        append_best_effort(
            context,
            owner,
            LedgerEvent::Refused {
                upload_id: reannounce_id,
                asset_id: asset.as_str().to_owned(),
                reason: "the asset was indexed while it was being re-announced".to_owned(),
            },
        )
        .await;
        return Ok(held(&existing, owner, album, asset.clone()));
    }

    let position = match context.upload.index().read(asset).await {
        Ok(row) => row.and_then(|row| row.position()),
        Err(error) => {
            tracing::error!(%error, %asset, "the restored row could not be read back for its position");
            None
        }
    };
    append_best_effort(
        context,
        owner,
        LedgerEvent::Indexed {
            upload_id: reannounce_id,
            asset_id: asset.as_str().to_owned(),
            sync_seq: position.map(|position| position.owner),
            album_seq: position.map(|position| position.album),
            receipt: None,
        },
    )
    .await;
    for event in lifecycle_events(chain, authority, album_retention_secs, position) {
        append_best_effort(context, owner, event).await;
    }
    attribute(context, caller, &restore.row).await;
    tracing::info!(%asset, %owner, ?position, walked = chain.walked.len(), "restored an index row from a re-announced manifest");
    Ok(Answer::Restored {
        asset: asset.clone(),
        sync_seq: position.map(|position| position.told_to(caller.as_str() == owner.as_str())),
    })
}

/// One lifecycle entry per manifest that is replayed as an op ([`Chain::ops`]), oldest first,
/// carrying `position` once the restore has minted one.
///
/// A manifest's hash is the next one's `prior_provenance_hash`, which is how the walk read it;
/// the head's is the hash of the bytes the client sent.
fn lifecycle_events(
    chain: &Chain,
    authority: &WritePrecondition,
    album_retention_secs: u64,
    position: Option<FeedPosition>,
) -> Vec<LedgerEvent> {
    chain
        .ops()
        .filter_map(|walked| {
            let core = &walked.manifest.core;
            op_token(core.action).map(|action| LedgerEvent::Lifecycle {
                terms: (core.action == Action::Delete)
                    .then(|| terms_of(authority, album_retention_secs, core)),
                asset_id: core.file_id.to_string(),
                action: action.to_owned(),
                manifest_hash: Some(walked.hash),
                sync_seq: position.map(|position| position.owner),
                album_seq: position.map(|position| position.album),
            })
        })
        .collect()
}

/// Append an entry that resolves what the restore already committed. Never fails the restore:
/// a lost entry is the crash case a rebuild already handles.
async fn append_best_effort(context: Reannounce<'_>, owner: &OwnerId, event: LedgerEvent) {
    let kind = event.kind();
    if let Err(error) = context
        .attestation
        .ledger()
        .append(
            owner,
            event,
            context.upload.clock().now(),
            context.attestation.signer(),
        )
        .await
    {
        tracing::error!(%error, %owner, kind, "the owner ledger could not record a re-announce; a rebuild will not be able to prove this owner's sequence");
    }
}

/// Attribute the restored blobs to the caller, once each.
///
/// Unlimited, as a rebuild charges: nothing new is stored, and an address already attributed (a
/// quota ledger restored from the same backup) is a no-op.
async fn attribute(context: Reannounce<'_>, caller: &UserId, row: &AssetRow) {
    let now = context.upload.clock().now();
    for blob in &row.blobs {
        if let Err(error) = context
            .quotas
            .charge(
                caller,
                &blob.address,
                blob.size,
                now,
                QuotaLimits::unlimited(),
            )
            .await
        {
            tracing::error!(%error, address = %blob.address, "a restored blob could not be attributed to its uploader");
        }
    }
}

#[cfg(test)]
mod tests;
