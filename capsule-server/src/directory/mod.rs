//! The published device directory — the port and its two adapters.
//!
//! [`InMemoryDeviceDirectory`] is the deterministic double and [`PostgresDeviceDirectory`] the
//! durable store (#446); both pass the one suite in [`conformance`].
//!
//! A user publishes a master-signed
//! [`DeviceDirectory`](capsule_core::crypto::keys::DeviceDirectory) as opaque canonical CBOR; the
//! accounts it shares an album with fetch it to pin and to verify manifests against
//! ([`crate::routes::directory`] says who may). Nothing downstream
//! of this works without it: a sync consumer cannot check who signed a manifest, and
//! revoke-all has no identity to anchor against.
//!
//! # Verbatim bytes, one projected field
//!
//! The server stores exactly the bytes the client signed and serves exactly those bytes back.
//! It decodes the document to read **one** field — `directory_version` — and never
//! re-serializes it. This is the same discipline as the upload envelope and the
//! provenance blob: a re-encoded signed structure is a structure whose signature no longer
//! verifies, and the failure looks like the *client's* bug.
//!
//! # The monotonic guard belongs to the store, not to a handler
//!
//! Invariant 23 — *a published directory's `directory_version` is **strictly greater** than the
//! version currently stored* — exists to stop a server rolling a directory back to un-revoke a
//! device. A handler that reads the stored version, compares, and then writes has a window
//! between the read and the write in which a concurrent publish can land, and two publishes
//! racing through that window can leave the *lower* version stored. So the comparison is an
//! operation on the port ([`DeviceDirectoryStore::publish`]) rather than a check a caller is
//! trusted to perform, and every adapter is obliged to make it atomic. That is the same lesson
//! as minting sequence numbers, applied before it could be got wrong here.
//!
//! # The identity anchor
//!
//! Invariant 23 reads in full: *"A published `DeviceDirectory` has `directory_version` strictly
//! greater than the version currently stored for that user, **and the master signature covers
//! it**."* The second clause needs a key, and the document does not carry one: it holds the
//! IK's signature over its core, and its `DeviceEntry` list holds *device* keys. So the server
//! needs an anchor before it can check anything.
//!
//! **The anchor is established on first publish and is immutable thereafter.** The publishing
//! client sends its identity public key beside the document (the `X-Capsule-Identity-Key`
//! header — the body stays the exact signed bytes, because those bytes are served back
//! verbatim). The first publish records it; every later publish must present the same key, and
//! the document must verify under it.
//!
//! A password account also carries the key it registered with, on its own row
//! ([`AccountRegistry::registered_key`](crate::auth::AccountRegistry::registered_key)), and the
//! publish route refuses a first directory under any other. So a stolen session token cannot pin a
//! key of its own in the window before the first publish. An account an identity provider created
//! has no such key and is still anchored here on first use.
//!
//! **Why leaving it unenforced was not an option.** Revoke-all is anchored by accepting a
//! candidate IK only if it verifies the account's stored directory. An authenticated caller who
//! published a document that verifies under no key would permanently disable that account's
//! global sign-out — the recovery path a user reaches for after a device is stolen, and the
//! ceremony designed so that a stolen session token could not deny it to them.
//!
//! **The migration the design warned about does not exist, because of when this landed.** No
//! deployment has stored a directory under this port — every adapter here is in-memory and the
//! server has no binary — so turning verification on costs nothing. Doing it after the first
//! deployment would have meant an account whose stored document does not verify, and refusing
//! to serve that document is another way to break the same recovery path.
//!
//! # Where each half of the check lives
//!
//! Verification is a pure function of bytes and a key, so it happens before the port is
//! touched. Deciding whether that key is *this account's* is state, so it happens inside the
//! same critical section as the version guard — otherwise two concurrent **first** publishes,
//! each self-consistent under its own key, could both pass a read-then-write anchor check and
//! whichever landed second would be stored under an anchor it does not verify against.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;

use crate::store::{StoreFuture, UserId};

/// The largest signed directory this server will accept.
///
/// A hybrid-signed directory is a few kilobytes per device; a few hundred devices is already
/// implausible. The bound is here rather than only on its route group's body-size cap because it
/// is a property of the document, not of the deployment.
pub const MAX_DIRECTORY_BYTES: usize = 512 * 1024;

/// A user's currently published directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedDirectory {
    /// The account it belongs to.
    pub user_id: UserId,
    /// The version projected out of the signed bytes — the only field the server reads.
    pub directory_version: u64,
    /// The client-signed canonical CBOR, exactly as it arrived.
    pub document: Vec<u8>,
    /// The identity public key the document verifies under, in
    /// [`HybridVerifyingKey::to_bytes`](capsule_core::crypto::keys::HybridVerifyingKey::to_bytes)
    /// layout.
    ///
    /// Raw bytes rather than the key type: this is a port record, and the anchor's storage form
    /// is what a `bytea` column holds. Comparison is over the bytes, which is what
    /// `HybridVerifyingKey`'s own equality does anyway.
    pub identity_key: Vec<u8>,
    /// When the server accepted it.
    pub published_at: Timestamp,
    /// The certificate that ended the account, canonical CBOR as it arrived. With one, no device
    /// the document lists may write any more. [`DeviceDirectoryStore::revoke`] alone sets it.
    pub revoked: Option<Vec<u8>>,
}

/// What storing an account's revocation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndOutcome {
    /// The account is ended.
    Revoked,
    /// It was before, and the first certificate stays.
    AlreadyRevoked,
    /// The account has no directory under that identity key. Nothing changed.
    IdentityMismatch,
}

/// The directory a new one was judged against.
///
/// The caller judges what needs keys: that the account's recovery key signed a new identity key
/// into the old one's place, and that the document did not drop the recovery key. This names what
/// it judged, so that a publish which came in between makes the judgement void.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Succession {
    /// The version in force when the caller judged.
    pub version: u64,
    /// The identity key in force then, where the new document is under its successor.
    pub rotated_from: Option<Vec<u8>>,
}

/// What a publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// Stored. The version now in force.
    Published {
        /// The accepted version, which equals the submitted one.
        directory_version: u64,
    },
    /// Refused: the submitted identity key is not this account's anchor.
    ///
    /// Carries nothing about the stored anchor. The anchor is public — it is the key every one
    /// of this account's directories verifies under, and anyone who has fetched one could
    /// recover it — but echoing it *here* would turn a refusal into a lookup, and a refusal
    /// that answers a question the caller did not ask is a refusal that will be used for it.
    IdentityMismatch,
    /// Refused: the account's owner ended it, and nothing brings it back.
    Revoked,
    /// Refused by invariant 23: the submitted version does not strictly advance.
    ///
    /// Carries the stored version, which is **not** a disclosure — a caller publishing to their
    /// own account may already fetch their own directory, and telling them what they are behind
    /// is the difference between a client that can recover and one that retries forever.
    Stale {
        /// The version currently in force.
        stored: u64,
    },
}

/// Where published directories live.
pub trait DeviceDirectoryStore: std::fmt::Debug + Send + Sync {
    /// Publish `record`, applying the identity anchor and invariant 23 atomically.
    ///
    /// An adapter **must** make both comparisons and the write one operation. A
    /// read-compare-write split by a handler is a rollback window, which is the exact thing
    /// invariant 23 exists to close — and for the anchor it is worse: two concurrent *first*
    /// publishes, each self-consistent under its own key, would both pass a read-then-write
    /// check and the account would end up anchored to a key its stored document does not verify
    /// under.
    ///
    /// The anchor is established by the first publish and moves only by a rotation. The
    /// caller has already verified the document's signature under `record.identity_key`; what
    /// this decides is whether that key is *this account's*.
    ///
    /// `after` is what the caller judged the document against, `None` for a first one. A store that
    /// holds another version by now answers [`PublishOutcome::Stale`]. The anchor moves to
    /// `record.identity_key` only from the key `after` says it was rotated from.
    fn publish(
        &self,
        record: PublishedDirectory,
        after: Option<Succession>,
    ) -> StoreFuture<'_, PublishOutcome>;

    /// End `user`'s account with `certificate`, which the caller verified under `identity_key`.
    /// One operation with the comparison of that key to the account's, so that a rotation in
    /// flight is either before it or refused after it.
    fn revoke<'a>(
        &'a self,
        user: &'a UserId,
        identity_key: &'a [u8],
        certificate: Vec<u8>,
    ) -> StoreFuture<'a, EndOutcome>;

    /// The directory currently published for `user`, or `None` if they have never published.
    fn fetch<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Option<PublishedDirectory>>;
}

/// Why `record` may not replace `stored`, or `None` when it may.
///
/// The anchor first, so that a document signed under the wrong key is refused for *that* reason
/// rather than for being stale — an attacker who guessed a high version would otherwise be told
/// which of the two checks they failed.
fn refusal(
    stored: Option<&PublishedDirectory>,
    record: &PublishedDirectory,
    after: Option<&Succession>,
) -> Option<PublishOutcome> {
    let user = &record.user_id;
    let Some(stored) = stored else {
        tracing::info!(%user, "a first device directory establishes this account's identity anchor");
        return None;
    };
    if stored.revoked.is_some() {
        tracing::warn!(%user, "a device directory publish was refused: the account is ended");
        return Some(PublishOutcome::Revoked);
    }
    let rotated = after.and_then(|after| after.rotated_from.as_ref()) == Some(&stored.identity_key);
    if stored.identity_key != record.identity_key && !rotated {
        tracing::warn!(
            %user,
            "a device directory publish was refused: it is signed under a key that is not this \
             account's identity anchor"
        );
        return Some(PublishOutcome::IdentityMismatch);
    }
    let judged = after.is_some_and(|after| after.version == stored.directory_version);
    if record.directory_version <= stored.directory_version || !judged {
        tracing::info!(
            %user,
            stored = stored.directory_version,
            submitted = record.directory_version,
            judged,
            "a device directory publish was refused: it does not advance the one in force"
        );
        return Some(PublishOutcome::Stale {
            stored: stored.directory_version,
        });
    }
    if rotated {
        tracing::warn!(%user, version = record.directory_version, "an account's identity key is replaced");
    }
    None
}

/// A deterministic in-memory adapter.
///
/// One mutex over the whole map, which is what makes [`Self::publish`]'s compare-and-set
/// atomic. [`PostgresDeviceDirectory`] gets the same property from a transaction-scoped advisory
/// lock on the account, which serialises an account's first publish too — the case a guarded
/// upsert could not, because there is no row yet for its `WHERE` clause to compare against.
#[derive(Debug, Default)]
pub struct InMemoryDeviceDirectory {
    published: Mutex<BTreeMap<UserId, PublishedDirectory>>,
}

impl InMemoryDeviceDirectory {
    /// An empty directory store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every published directory, with publication held off until the guard drops.
    pub(crate) fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<UserId, PublishedDirectory>> {
        lock(&self.published)
    }
}

/// Take the lock, recovering from a poisoned mutex.
///
/// A panic while holding it leaves the map intact — every mutation is a single `insert` — so
/// refusing every later publish would turn one panic into a permanently broken account.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl DeviceDirectoryStore for InMemoryDeviceDirectory {
    fn publish(
        &self,
        record: PublishedDirectory,
        after: Option<Succession>,
    ) -> StoreFuture<'_, PublishOutcome> {
        Box::pin(async move {
            let mut published = lock(&self.published);
            if let Some(refused) = refusal(published.get(&record.user_id), &record, after.as_ref())
            {
                return Ok(refused);
            }
            let accepted = record.directory_version;
            tracing::info!(
                user = %record.user_id,
                version = accepted,
                bytes = record.document.len(),
                "a device directory was published"
            );
            published.insert(record.user_id.clone(), record);
            Ok(PublishOutcome::Published {
                directory_version: accepted,
            })
        })
    }

    fn revoke<'a>(
        &'a self,
        user: &'a UserId,
        identity_key: &'a [u8],
        certificate: Vec<u8>,
    ) -> StoreFuture<'a, EndOutcome> {
        Box::pin(async move {
            let mut published = lock(&self.published);
            let Some(held) = published
                .get_mut(user)
                .filter(|held| held.identity_key == identity_key)
            else {
                return Ok(EndOutcome::IdentityMismatch);
            };
            if held.revoked.is_some() {
                return Ok(EndOutcome::AlreadyRevoked);
            }
            held.revoked = Some(certificate);
            tracing::warn!(%user, "an account was ended by its owner");
            Ok(EndOutcome::Revoked)
        })
    }

    fn fetch<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Option<PublishedDirectory>> {
        Box::pin(async move { Ok(lock(&self.published).get(user).cloned()) })
    }
}

/// Why a submitted document could not be read as a directory.
#[derive(Debug, thiserror::Error)]
pub enum MalformedDirectory {
    /// The bytes are not a decodable signed directory.
    #[error("the document is not a decodable device directory: {0}")]
    Undecodable(String),
    /// The document is larger than any legitimate directory.
    #[error("the document is {size} bytes, past the {MAX_DIRECTORY_BYTES}-byte ceiling")]
    TooLarge {
        /// How large it was.
        size: usize,
    },
    /// The document belongs to somebody else.
    ///
    /// A caller may publish only their own directory. The `user_id` inside the *signed* core is
    /// what is compared, not a path parameter, so this is a statement about what was signed.
    #[error("the directory names a different account")]
    WrongAccount,
    /// The submitted identity key is not a readable hybrid verifying key.
    #[error("the identity key could not be read: {0}")]
    UnreadableIdentityKey(String),
    /// The document does not verify under the submitted identity key.
    ///
    /// Distinct from [`MalformedDirectory::Undecodable`] because the client's remedy differs:
    /// one is a serialization bug, the other is a document signed by the wrong key or altered
    /// after signing.
    #[error("the directory's master signature does not verify under the submitted identity key")]
    SignatureInvalid,
}

/// Read `document` as a signed directory of `user`, and check its master signature.
///
/// The signature check is here rather than in the store because it is a pure function of bytes
/// and a key — it needs no state, cannot race, and belongs where a malformed document is
/// already being refused. Whether `identity_key` is *this account's* anchor is a separate
/// question, and a stateful one: [`DeviceDirectoryStore::publish`] answers it.
///
/// # Errors
///
/// Returns [`MalformedDirectory`] when the bytes are not a directory, are implausibly large,
/// name an account other than `user`, carry an unreadable identity key, or do not verify under
/// it.
pub fn read_directory(
    document: &[u8],
    user: &UserId,
    identity_key: &[u8],
) -> Result<capsule_core::crypto::keys::DeviceDirectory, MalformedDirectory> {
    if document.len() > MAX_DIRECTORY_BYTES {
        return Err(MalformedDirectory::TooLarge {
            size: document.len(),
        });
    }
    let directory: capsule_core::crypto::keys::DeviceDirectory =
        capsule_core::cbor::from_slice(document)
            .map_err(|error| MalformedDirectory::Undecodable(error.to_string()))?;

    // The account is taken from the *signed* core rather than from the request, so a caller
    // cannot publish a document signed for one account under another's name.
    if directory.core.user_id.to_string() != user.as_str() {
        return Err(MalformedDirectory::WrongAccount);
    }

    // Invariant 23's second clause. Refused here, before the store is touched, so a
    // document that verifies under nothing never reaches the table — which is the state that
    // would brick revoke-all for this account.
    let key = capsule_core::crypto::keys::HybridVerifyingKey::from_bytes(identity_key)
        .map_err(|error| MalformedDirectory::UnreadableIdentityKey(error.to_string()))?;
    if !directory.verify(&key) {
        return Err(MalformedDirectory::SignatureInvalid);
    }

    Ok(directory)
}

/// The device-directory module's collaborators, as one injectable value.
#[derive(Debug, Clone)]
pub struct DeviceDirectoryContext {
    store: Arc<dyn DeviceDirectoryStore>,
    clock: Arc<dyn crate::store::Clock>,
}

impl DeviceDirectoryContext {
    /// Assembles the module from its collaborators.
    pub fn new(store: Arc<dyn DeviceDirectoryStore>, clock: Arc<dyn crate::store::Clock>) -> Self {
        Self { store, clock }
    }

    /// Where published directories live.
    pub fn store(&self) -> &dyn DeviceDirectoryStore {
        self.store.as_ref()
    }

    /// The trusted clock a publication is stamped from.
    pub fn clock(&self) -> &dyn crate::store::Clock {
        self.clock.as_ref()
    }
}

pub mod conformance;
pub mod postgres;
pub mod succession;

pub use postgres::PostgresDeviceDirectory;

#[cfg(test)]
mod tests;
