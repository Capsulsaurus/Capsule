//! Custody receipts — the server's signed admission of what it accepted — and the
//! signed storage attestation ([`sign_storage_attestation`]) the same key puts on a durability
//! verdict when a client asks for one.
//!
//! # What a receipt is for
//!
//! The manifest envelope proves what a client *claimed and signed*. A receipt proves what the
//! server *accepted*, over a ciphertext hash the server recomputed itself. Before dropping the
//! only local copy of a photo a client requires a verified receipt for the write, so a server
//! that quietly withholds receipts never becomes the sole holder of an only copy — and one that
//! later loses the bytes has already signed a statement it cannot take back.
//!
//! The type is [`capsule_core::crypto::receipts::CustodyReceipt`], shared with the client rather
//! than mirrored. A signed structure defined at both ends is one added field away from
//! a signature that stops verifying.
//!
//! # The chain is the log, and it is minted where it is written
//!
//! Every owner's receipts are one chain (#1242): a receipt carries its owner, a `receipt_seq` that
//! counts from 1 in that owner's chain, and a `prior_receipt_hash` over its predecessor. Both are **inside the signed core**, so the
//! signature cannot be computed until the position is allocated — which is why
//! [`ReceiptLog::issue`] takes a [`ReceiptSigner`] and does the whole thing in one operation
//! rather than handing a caller a sequence number to sign against. A caller that read the head,
//! signed, and then appended would let two concurrent finalizations sign the same position, and
//! the chain would fork with both halves validly signed. It is the hazard of a sequence mint
//! that reads before it writes, in a place where getting it wrong produces *forged-looking*
//! evidence rather than a missing entry.
//!
//! The signer is passed in rather than held by the store: a log is a table, and key material has
//! no business in one.
//!
//! # Issued with the index rows, in one transaction
//!
//! The contract (threat-model invariant 33, and Transfer — Upload § Finalization) is that the
//! receipt and the index rows recording the blob commit **together**: there is never an indexed
//! blob without a receipt, and never a receipt without custody. Both directions matter. A
//! receipt is evidence a client may keep forever, so one attesting to a write that never landed
//! cannot be withdrawn from whoever already has it; and an indexed blob with no receipt is a
//! write the client is never told it may release its local copy for.
//!
//! So finalization does not call [`ReceiptLog::issue`] after the index. It hands the draft and
//! the signer to the index itself — [`crate::index::AssetIndex::record_blob_with_receipt`] and
//! [`crate::index::AssetIndex::apply_op_with_receipt`] — and each index adapter appends the
//! receipt inside the critical section that writes its rows: the Postgres index in the same
//! transaction, through `postgres::issue_in`, over the same `custody_receipts` table this log
//! reads; the in-memory index under its own lock, through `InMemoryReceipts::append`, into the
//! log it shares with the [`AttestationContext`].
//!
//! [`ReceiptLog::issue`] remains for the one finalization that writes no index row: a member of
//! a `replace` bundle other than its manifest, whose bytes the manifest applies later. With
//! nothing else to commit, the receipt is the whole durable write and is atomic on its own.
//!
//! # One durable copy, in the owner ledger
//!
//! The `indexed` ledger entry that follows the transaction carries the receipt, and once it is
//! durable the log drops its bytes and keeps where they are ([`ReceiptLog::ledgered`]). So a
//! receipt is read through [`AttestationContext::receipts_for_asset`], which knows both places.
//! [`fill`] finishes a move that a crash cut short. Version 1 receipts, whose one chain spanned the
//! server, are filed beside the owner's own chain and still verify.
//!
//! # Adapters
//!
//! [`InMemoryReceipts`] is the deterministic double, [`postgres::PostgresReceipts`] the durable
//! log, and [`conformance`] the suite both pass. Both build the receipt through one shared
//! function, so the signed shape cannot differ between them.

use std::sync::{Arc, Mutex};

use capsule_core::crypto::attestation_keys::attestation_key_id;
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use capsule_core::crypto::keys::{HybridSignature, HybridSigningKey};
use capsule_core::crypto::receipts::{
    CustodyReceipt, CustodyReceiptCore, RECEIPT_VERSION, RECEIPT_VERSION_V1,
};
use capsule_core::crypto::signed_kind::SignedKind;
use capsule_core::crypto::storage_attestation::{
    AttestationNonce, AttestedAsset, STORAGE_ATTESTATION_VERSION, StorageAttestation,
    StorageAttestationCore,
};
use jiff::Timestamp;

use crate::store::{AssetId, OwnerId, StoreError, StoreFuture, UploadId};

/// The version number a receipt is filed under, from its signed version.
///
/// `None` for a version this server never issued.
pub(crate) fn version_number(receipt: &CustodyReceipt) -> Option<i16> {
    match receipt.core.version.as_str() {
        RECEIPT_VERSION_V1 => Some(1),
        RECEIPT_VERSION => Some(2),
        _ => None,
    }
}

/// Whatever can sign a receipt core under the server's attestation key.
///
/// A trait so the key can be a process-local `HybridSigningKey` today and an HSM handle later
/// without the log or the finalization path noticing. It carries the two identifying fields the
/// receipt commits to, because a signature and the identity it is attributed to have to come
/// from the same place — a signer that let a caller supply its own `server_key_id` would let a
/// receipt name a key that did not sign it.
pub trait ReceiptSigner: std::fmt::Debug + Send + Sync {
    /// This server's canonical origin. Binds a receipt to one server, which is what makes a
    /// cross-server replay refusable.
    fn server_id(&self) -> &str;

    /// The attestation key's fingerprint. Survives rotation: a pre-rotation receipt still
    /// verifies because it names the key that signed it.
    fn key_id(&self) -> Hash32;

    /// The public half.
    ///
    /// On the *signer* rather than beside it, because a key that cannot be published cannot
    /// produce verifiable receipts — and a receipt nobody can verify is the server claiming
    /// accountability it does not have. Requiring it here makes publishing the active key a
    /// consequence of being able to sign at all.
    fn verifying_key(&self) -> capsule_core::crypto::keys::HybridVerifyingKey;

    /// Sign the canonical core bytes of an object of `kind`.
    fn sign(&self, kind: SignedKind, bytes: &[u8]) -> HybridSignature;
}

/// A process-local attestation key.
///
/// The **attestation** key, deliberately distinct from the operational one that signs access
/// tokens: they have different lifetimes, different blast radii, and a receipt that verified
/// under the token key would let anything holding that key manufacture custody evidence.
pub struct LocalAttestationKey {
    server_id: String,
    signing: HybridSigningKey,
    key_id: Hash32,
}

/// Hand-written so a key never reaches a log line.
///
/// `HybridSigningKey` implements no `Debug` of its own, which is the right default and the
/// reason this is spelled out rather than derived: the identity is printable, the secret is not.
impl std::fmt::Debug for LocalAttestationKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalAttestationKey")
            .field("server_id", &self.server_id)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl LocalAttestationKey {
    /// Build from a signing key and this server's origin.
    ///
    /// The fingerprint is derived from the verifying key rather than supplied, so it cannot
    /// disagree with the key that actually signs.
    pub fn new(server_id: impl Into<String>, signing: HybridSigningKey) -> Self {
        let key_id = attestation_key_id(&signing.verifying_key());
        Self {
            server_id: server_id.into(),
            signing,
            key_id,
        }
    }

    /// The public half, for publication in the key history clients pin against.
    pub fn verifying_key(&self) -> capsule_core::crypto::keys::HybridVerifyingKey {
        self.signing.verifying_key()
    }
}

/// One key in the published, append-only history.
///
/// Append-only is what makes a receipt verifiable for the life of the asset it covers: a
/// receipt names the key that signed it, so a key retired years ago must still be resolvable
/// or every receipt under it becomes unverifiable at once — which is indistinguishable, from
/// the outside, from the server having forged them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedKey {
    /// The fingerprint a receipt's `server_key_id` selects on.
    pub key_id: Hash32,
    /// The public half.
    pub public: capsule_core::crypto::keys::HybridVerifyingKey,
    /// When it began signing.
    pub active_from: Timestamp,
    /// When it stopped, or `None` while it is the active key.
    pub active_to: Option<Timestamp>,
    /// The signature of the key before it, which lets a client that pinned that one follow it.
    pub succession: Option<HybridSignature>,
}

impl PublishedKey {
    /// The entry of a key that signs now and that no other preceded.
    pub fn first(signer: &dyn ReceiptSigner, active_from: Timestamp) -> Self {
        Self {
            key_id: signer.key_id(),
            public: signer.verifying_key(),
            active_from,
            active_to: None,
            succession: None,
        }
    }
}

impl ReceiptSigner for LocalAttestationKey {
    fn server_id(&self) -> &str {
        &self.server_id
    }

    fn key_id(&self) -> Hash32 {
        self.key_id
    }

    fn verifying_key(&self) -> capsule_core::crypto::keys::HybridVerifyingKey {
        self.signing.verifying_key()
    }

    fn sign(&self, kind: SignedKind, bytes: &[u8]) -> HybridSignature {
        self.signing.sign(kind, bytes)
    }
}

/// Everything a receipt needs that is not the chain position or the signature.
///
/// The facts the *server* established, not the ones the client declared: `ciphertext_hash` and
/// `size` are what finalization recomputed and stored, which is the whole evidentiary value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptDraft {
    /// Whose chain the receipt extends: the owner of the asset it covers.
    pub owner_id: OwnerId,
    /// The primitive bundle the write used.
    pub crypto_suite_id: u16,
    /// The album's pinned protocol date.
    pub protocol_version: String,
    /// The session that produced custody.
    pub upload_id: UploadId,
    /// The asset the blob belongs to.
    pub asset_id: AssetId,
    /// The blob's role, as the wire spells it.
    pub blob_role: String,
    /// The content address the server recomputed over the bytes it stored.
    pub ciphertext_hash: Hash32,
    /// Those bytes' length.
    pub size: u64,
    /// The manifest envelope's hash, when the write carries one.
    pub envelope_hash: Option<Hash32>,
    /// The account the storage is attributed to.
    pub uploaded_by_user: String,
    /// The device that uploaded, when the manifest named one.
    pub uploaded_by_device: Option<String>,
    /// The server's own clock at the commit.
    pub received_at: String,
}

/// Where a filed receipt's bytes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptPlace {
    /// In the log, because the owner ledger is not known to hold them yet.
    Held(Box<CustodyReceipt>),
    /// In the owner ledger, at this position, and nowhere else.
    Ledger(u64),
}

/// What the log keeps of a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiledReceipt {
    /// Whose receipt it is. `None` for a version 1 receipt whose asset has no row.
    pub owner: Option<OwnerId>,
    /// Its version: positions of two versions are of two chains.
    pub version: u16,
    /// Its position in its chain.
    pub seq: u64,
    /// The hash of its signed bytes.
    pub hash: Hash32,
    /// The asset it covers.
    pub asset_id: AssetId,
    /// Where its bytes are.
    pub place: ReceiptPlace,
}

/// The append-only receipt log.
///
/// Append-only is a property of the port, not a convention: there is no operation that replaces
/// or removes a receipt, so invariant 33's "any overwrite or delete attempt is rejected at the
/// structural layer" is satisfied by the absence of a method rather than by a check.
pub trait ReceiptLog: std::fmt::Debug + Send + Sync {
    /// Allocate the next chain position, sign, and append — one operation.
    ///
    /// See the module docs for why this is not three.
    fn issue<'a>(
        &'a self,
        draft: ReceiptDraft,
        signer: &'a dyn ReceiptSigner,
    ) -> StoreFuture<'a, CustodyReceipt>;

    /// The receipt issued for `upload`, or `None`.
    fn filed_for_upload<'a>(
        &'a self,
        upload: &'a UploadId,
    ) -> StoreFuture<'a, Option<FiledReceipt>>;

    /// Every receipt covering `asset`, the version 1 ones first and each chain in order.
    fn filed_for_asset<'a>(&'a self, asset: &'a AssetId) -> StoreFuture<'a, Vec<FiledReceipt>>;

    /// Note that the owner ledger holds the receipt that hashes to `hash`, at `ledger_seq`, and drop
    /// the bytes held here. A receipt whose bytes are dropped already is left as it is.
    fn ledgered<'a>(&'a self, hash: &'a Hash32, ledger_seq: u64) -> StoreFuture<'a, ()>;

    /// File `receipt`, which `owner`'s ledger holds at `ledger_seq`, if it is not filed, and raise
    /// the head of the owner's chain to it. Answers whether it was missing. For a rebuild.
    fn refile<'a>(
        &'a self,
        owner: &'a OwnerId,
        receipt: &'a CustodyReceipt,
        ledger_seq: u64,
    ) -> StoreFuture<'a, bool>;

    /// The owners with receipts, or with `held` only those with one whose bytes are still here.
    fn owners(&self, held: bool) -> StoreFuture<'_, Vec<OwnerId>>;

    /// Up to `limit` of `owner`'s receipts past the version and position `after`, in that order.
    fn page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: Option<(u16, u64)>,
        limit: usize,
    ) -> StoreFuture<'a, Vec<FiledReceipt>>;
}

/// A deterministic in-memory receipt log.
///
/// It keeps every receipt it issued even after [`ReceiptLog::ledgered`], which a durable log does
/// not, so a test can read what was signed ([`Self::for_upload`]). The port never answers from that
/// copy.
#[derive(Debug, Default)]
pub struct InMemoryReceipts {
    inner: Mutex<Vec<Filed>>,
}

/// One filed receipt.
#[derive(Debug)]
struct Filed {
    owner: OwnerId,
    version: u16,
    receipt: CustodyReceipt,
    ledger_seq: Option<u64>,
}

impl Filed {
    fn view(&self) -> FiledReceipt {
        FiledReceipt {
            owner: Some(self.owner.clone()),
            version: self.version,
            seq: self.receipt.core.receipt_seq,
            hash: chain_hash(&self.receipt),
            asset_id: AssetId::new(self.receipt.core.asset_id.as_str()),
            place: self.ledger_seq.map_or_else(
                || ReceiptPlace::Held(Box::new(self.receipt.clone())),
                ReceiptPlace::Ledger,
            ),
        }
    }

    fn position(&self) -> (u16, u64) {
        (self.version, self.receipt.core.receipt_seq)
    }
}

impl InMemoryReceipts {
    /// An empty log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate the next position in the owner's chain, sign and append, or answer the receipt
    /// already issued for this upload — `None` when the owner ledger already holds that one.
    ///
    /// Synchronous and infallible, so the in-memory index can call it under its own lock.
    pub(crate) fn append(
        &self,
        draft: ReceiptDraft,
        signer: &dyn ReceiptSigner,
    ) -> Option<CustodyReceipt> {
        let mut filed = lock(&self.inner);
        // A retried finalization must not mint a second receipt for one custody event: the
        // chain would then carry two signed statements about the same bytes, which is
        // indistinguishable from the server double-counting.
        if let Some(existing) = filed
            .iter()
            .find(|filed| filed.receipt.core.upload_id == draft.upload_id.as_str())
        {
            return existing
                .ledger_seq
                .is_none()
                .then(|| existing.receipt.clone());
        }
        // Position and predecessor, allocated under the lock the append happens under.
        let owner = draft.owner_id.clone();
        let head = filed
            .iter()
            .filter(|filed| filed.owner == owner && filed.version == 2)
            .max_by_key(|filed| filed.position());
        let receipt_seq = head.map_or(1, |head| head.receipt.core.receipt_seq + 1);
        let prior = head.map(|head| chain_hash(&head.receipt));
        let receipt = sign_receipt(draft, signer, receipt_seq, prior);
        tracing::info!(
            upload_id = %receipt.core.upload_id,
            asset = %receipt.core.asset_id,
            %owner,
            receipt_seq,
            "issued a custody receipt"
        );
        filed.push(Filed {
            owner,
            version: 2,
            receipt: receipt.clone(),
            ledger_seq: None,
        });
        Some(receipt)
    }

    /// The receipt issued for `upload`, wherever its bytes are now. For a test.
    ///
    /// # Errors
    ///
    /// Never; the signature is the port's.
    #[expect(
        clippy::unused_async,
        reason = "it reads like the port it stands in for"
    )]
    pub async fn for_upload(
        &self,
        upload: &UploadId,
    ) -> Result<Option<CustodyReceipt>, StoreError> {
        Ok(lock(&self.inner)
            .iter()
            .find(|filed| filed.receipt.core.upload_id == upload.as_str())
            .map(|filed| filed.receipt.clone()))
    }

    /// Every receipt issued for `asset`, wherever its bytes are now. For a test.
    ///
    /// # Errors
    ///
    /// Never; the signature is the port's.
    #[expect(
        clippy::unused_async,
        reason = "it reads like the port it stands in for"
    )]
    pub async fn for_asset(&self, asset: &AssetId) -> Result<Vec<CustodyReceipt>, StoreError> {
        Ok(lock(&self.inner)
            .iter()
            .filter(|filed| filed.receipt.core.asset_id == asset.as_str())
            .map(|filed| filed.receipt.clone())
            .collect())
    }
}

/// Take the lock, recovering from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What [`ReceiptLog::issue`] answers when the upload's receipt left the log.
fn already_ledgered() -> StoreError {
    StoreError::Rejected {
        store: "receipts",
        detail: "the upload's receipt is in the owner ledger already".to_owned(),
    }
}

impl ReceiptLog for InMemoryReceipts {
    fn issue<'a>(
        &'a self,
        draft: ReceiptDraft,
        signer: &'a dyn ReceiptSigner,
    ) -> StoreFuture<'a, CustodyReceipt> {
        Box::pin(async move { self.append(draft, signer).ok_or_else(already_ledgered) })
    }

    fn filed_for_upload<'a>(
        &'a self,
        upload: &'a UploadId,
    ) -> StoreFuture<'a, Option<FiledReceipt>> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .iter()
                .find(|filed| filed.receipt.core.upload_id == upload.as_str())
                .map(Filed::view))
        })
    }

    fn filed_for_asset<'a>(&'a self, asset: &'a AssetId) -> StoreFuture<'a, Vec<FiledReceipt>> {
        Box::pin(async move {
            let filed = lock(&self.inner);
            let mut found: Vec<&Filed> = filed
                .iter()
                .filter(|filed| filed.receipt.core.asset_id == asset.as_str())
                .collect();
            found.sort_by_key(|filed| filed.position());
            Ok(found.into_iter().map(Filed::view).collect())
        })
    }

    fn ledgered<'a>(&'a self, hash: &'a Hash32, ledger_seq: u64) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            for filed in lock(&self.inner).iter_mut() {
                if filed.ledger_seq.is_none() && chain_hash(&filed.receipt) == *hash {
                    filed.ledger_seq = Some(ledger_seq);
                }
            }
            Ok(())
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
            let mut filed = lock(&self.inner);
            if filed
                .iter()
                .any(|filed| filed.receipt.core.upload_id == receipt.core.upload_id)
            {
                return Ok(false);
            }
            filed.push(Filed {
                owner: owner.clone(),
                version: version.unsigned_abs(),
                receipt: receipt.clone(),
                ledger_seq: Some(ledger_seq),
            });
            Ok(true)
        })
    }

    fn owners(&self, held: bool) -> StoreFuture<'_, Vec<OwnerId>> {
        Box::pin(async move {
            let owners: std::collections::BTreeSet<OwnerId> = lock(&self.inner)
                .iter()
                .filter(|filed| !held || filed.ledger_seq.is_none())
                .map(|filed| filed.owner.clone())
                .collect();
            Ok(owners.into_iter().collect())
        })
    }

    fn page<'a>(
        &'a self,
        owner: &'a OwnerId,
        after: Option<(u16, u64)>,
        limit: usize,
    ) -> StoreFuture<'a, Vec<FiledReceipt>> {
        Box::pin(async move {
            let filed = lock(&self.inner);
            let mut found: Vec<&Filed> = filed
                .iter()
                .filter(|filed| {
                    filed.owner == *owner && after.is_none_or(|after| filed.position() > after)
                })
                .collect();
            found.sort_by_key(|filed| filed.position());
            Ok(found.into_iter().take(limit).map(Filed::view).collect())
        })
    }
}

/// The version `receipt` is filed under in `owner`'s name, refused when it says another owner's.
pub(crate) fn filable(owner: &OwnerId, receipt: &CustodyReceipt) -> Result<i16, StoreError> {
    let refused = |detail: String| StoreError::Rejected {
        store: "receipts",
        detail,
    };
    let version = version_number(receipt).ok_or_else(|| {
        refused(format!(
            "`{}` is not a version known here",
            receipt.core.version
        ))
    })?;
    if version > 1 && receipt.core.owner_id.as_deref() != Some(owner.as_str()) {
        return Err(refused(format!(
            "a receipt in {owner}'s ledger is another owner's"
        )));
    }
    Ok(version)
}

/// Sign `draft` at chain position `receipt_seq`, after the receipt `prior_receipt_hash` names.
///
/// The one place a receipt core is assembled, shared by every [`ReceiptLog`] adapter. The
/// position and the predecessor are the adapter's to allocate under its own lock; everything
/// else about the receipt is decided here, so two adapters cannot sign two different shapes of
/// the same custody event.
pub(crate) fn sign_receipt(
    draft: ReceiptDraft,
    signer: &dyn ReceiptSigner,
    receipt_seq: u64,
    prior_receipt_hash: Option<Hash32>,
) -> CustodyReceipt {
    let core = CustodyReceiptCore {
        version: RECEIPT_VERSION.to_owned(),
        crypto_suite_id: draft.crypto_suite_id,
        protocol_version: draft.protocol_version,
        server_id: signer.server_id().to_owned(),
        server_key_id: signer.key_id(),
        owner_id: Some(draft.owner_id.as_str().to_owned()),
        receipt_seq,
        prior_receipt_hash,
        upload_id: draft.upload_id.as_str().to_owned(),
        asset_id: draft.asset_id.as_str().to_owned(),
        blob_role: draft.blob_role,
        ciphertext_hash: draft.ciphertext_hash,
        size: draft.size,
        envelope_hash: draft.envelope_hash,
        uploaded_by_user: draft.uploaded_by_user,
        uploaded_by_device: draft.uploaded_by_device,
        received_at: draft.received_at,
        unknown: Default::default(),
    };
    CustodyReceipt {
        server_sig: signer.sign(SignedKind::CustodyReceipt, &core.signing_bytes()),
        core,
    }
}

/// Sign a durability verdict as a [`StorageAttestation`] for `account`, echoing `nonce`.
///
/// Under the same attestation key as a receipt, and for the same reason: the attestation is
/// evidence a client keeps, and only the key whose history the server publishes append-only
/// makes it verifiable for as long as the client keeps it. The two cannot be
/// confused: each is signed as its own [`SignedKind`].
///
/// Not logged in the chain: a verdict is a point-in-time read, not a custody event, and a log
/// entry per audit would make the receipt log's length a function of how often clients ask.
pub fn sign_storage_attestation(
    signer: &dyn ReceiptSigner,
    account: &str,
    nonce: AttestationNonce,
    checked_at: String,
    verdicts: Vec<AttestedAsset>,
) -> StorageAttestation {
    let core = StorageAttestationCore {
        version: STORAGE_ATTESTATION_VERSION.to_owned(),
        server_id: signer.server_id().to_owned(),
        server_key_id: signer.key_id(),
        account: account.to_owned(),
        nonce,
        checked_at,
        verdicts,
        unknown: Default::default(),
    };
    tracing::debug!(
        %account,
        assets = core.verdicts.len(),
        "signed a storage attestation"
    );
    StorageAttestation {
        server_sig: signer.sign(SignedKind::StorageAttestation, &core.signing_bytes()),
        core,
    }
}

/// The hash a receipt's successor names as its `prior_receipt_hash`.
pub(crate) fn chain_hash(receipt: &CustodyReceipt) -> Hash32 {
    hash_bytes(&receipt.to_canonical_cbor())
}

/// The attestation module's collaborators.
///
/// The [owner ledger](crate::ledger) rides here because the attestation key signs its entries
/// exactly as it signs receipts, and every writer — finalization, a drop adoption, a lifecycle
/// op, a directory publish — already holds this context.
#[derive(Debug, Clone)]
pub struct AttestationContext {
    receipts: Arc<dyn ReceiptLog>,
    signer: Arc<dyn ReceiptSigner>,
    history: Vec<PublishedKey>,
    ledger: Arc<dyn crate::ledger::OwnerLedger>,
}

impl AttestationContext {
    /// Assembles the module from its log and its active key.
    ///
    /// The active key's published entry is **derived from the signer**, never supplied
    /// alongside it. A server that issued receipts naming a key it did not publish would emit
    /// evidence nobody can check, and that failure is silent on the issuing side — so it is
    /// made unrepresentable rather than validated.
    pub fn new(
        receipts: Arc<dyn ReceiptLog>,
        signer: Arc<dyn ReceiptSigner>,
        active_from: Timestamp,
    ) -> Self {
        let history = vec![PublishedKey::first(signer.as_ref(), active_from)];
        Self {
            receipts,
            signer,
            history,
            // The deterministic double until a deployment names its blob root's ledger: a
            // context nobody gave a ledger still records, so no test path skips the append.
            ledger: Arc::new(crate::ledger::InMemoryLedger::new()),
        }
    }

    /// The same, appending to `ledger` — the blob root's, in a deployment.
    #[must_use]
    pub fn with_ledger(mut self, ledger: Arc<dyn crate::ledger::OwnerLedger>) -> Self {
        self.ledger = ledger;
        self
    }

    /// The owner ledger every index and directory write appends to.
    pub fn ledger(&self) -> &dyn crate::ledger::OwnerLedger {
        self.ledger.as_ref()
    }

    /// Append `event` to `owner`'s ledger, signed by this context's attestation key.
    ///
    /// The one call every producer makes, so no producer can sign an entry under a key other
    /// than the one its receipts name. Durable before it returns, as
    /// [`OwnerLedger::append`](crate::ledger::OwnerLedger::append) is.
    pub async fn append_to_ledger(
        &self,
        owner: &crate::store::OwnerId,
        event: crate::ledger::LedgerEvent,
        recorded_at: Timestamp,
    ) -> Result<crate::ledger::LedgerEntry, crate::ledger::LedgerError> {
        let kind = event.kind();
        let entry = self
            .ledger
            .append(owner, event, recorded_at, self.signer.as_ref())
            .await?;
        tracing::debug!(%owner, kind, ledger_seq = entry.core.seq, "appended an owner-ledger entry");
        if let Some(receipt) = entry.core.event.receipt()
            && let Err(error) = self
                .receipts
                .ledgered(&chain_hash(receipt), entry.core.seq)
                .await
        {
            tracing::warn!(
                %owner,
                ledger_seq = entry.core.seq,
                %error,
                "the database keeps a receipt the ledger now holds; the next start drops it"
            );
        }
        Ok(entry)
    }

    /// The same, publishing `history` in place of the active key alone.
    ///
    /// Only a [`KeyHistory`](rotation::KeyHistory) will do, since that was checked to end in the
    /// key that signs.
    #[must_use]
    pub fn with_history(mut self, history: rotation::KeyHistory) -> Self {
        self.history = history.into_keys();
        self
    }

    /// The published, append-only key history — oldest first, active last.
    pub fn history(&self) -> &[PublishedKey] {
        &self.history
    }

    /// The published key `key_id` names, if this server has ever signed with it.
    ///
    /// What a `server_key_id` resolves through, and what makes rotation continuous.
    pub fn resolve(&self, key_id: &Hash32) -> Option<&PublishedKey> {
        self.history.iter().find(|key| &key.key_id == key_id)
    }

    /// The append-only log.
    pub fn receipts(&self) -> &dyn ReceiptLog {
        self.receipts.as_ref()
    }

    /// The receipt issued for `upload`, from wherever its bytes are.
    ///
    /// # Errors
    ///
    /// Propagates a store failure, and answers [`StoreError::Corrupt`] when a filed receipt
    /// is not where the log says: a lost receipt is never answered as one that was never issued.
    pub async fn receipt_for_upload(
        &self,
        upload: &UploadId,
    ) -> Result<Option<CustodyReceipt>, StoreError> {
        match self.receipts.filed_for_upload(upload).await? {
            Some(filed) => self.receipt_of(filed).await.map(Some),
            None => Ok(None),
        }
    }

    /// Every receipt covering `asset`, from wherever their bytes are.
    ///
    /// # Errors
    ///
    /// As [`Self::receipt_for_upload`].
    pub async fn receipts_for_asset(
        &self,
        asset: &AssetId,
    ) -> Result<Vec<CustodyReceipt>, StoreError> {
        let mut found = Vec::new();
        for filed in self.receipts.filed_for_asset(asset).await? {
            found.push(self.receipt_of(filed).await?);
        }
        Ok(found)
    }

    /// The bytes of `filed`, checked against the hash it was filed under.
    async fn receipt_of(&self, filed: FiledReceipt) -> Result<CustodyReceipt, StoreError> {
        let ledger_seq = match filed.place {
            ReceiptPlace::Held(receipt) => return Ok(*receipt),
            ReceiptPlace::Ledger(ledger_seq) => ledger_seq,
        };
        let entry = match &filed.owner {
            Some(owner) => self
                .ledger
                .entry(owner, ledger_seq)
                .await
                .map_err(|error| StoreError::Unavailable {
                    store: "ledger",
                    detail: error.to_string(),
                })?,
            None => None,
        };
        entry
            .as_ref()
            .and_then(|entry| entry.core.event.receipt())
            .filter(|receipt| chain_hash(receipt) == filed.hash)
            .cloned()
            .ok_or_else(|| {
                tracing::error!(
                    owner = ?filed.owner,
                    receipt_seq = filed.seq,
                    ledger_seq,
                    "a custody receipt is not where the owner ledger should hold it"
                );
                StoreError::Unavailable {
                    store: "receipts",
                    detail: format!("receipt {} is not at ledger entry {ledger_seq}", filed.seq),
                }
            })
    }

    /// The attestation key.
    pub fn signer(&self) -> &dyn ReceiptSigner {
        self.signer.as_ref()
    }

    /// The same, for a collaborator that outlives the borrow.
    pub(crate) fn shared_signer(&self) -> Arc<dyn ReceiptSigner> {
        self.signer.clone()
    }
}

pub mod conformance;
pub mod fill;
pub mod postgres;
pub mod rotation;

pub use self::postgres::PostgresReceipts;

#[cfg(test)]
mod tests;
