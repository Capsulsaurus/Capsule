//! Handing members the keys they cannot compute, and deciding whose hand to take them from. MLS
//! says which leaf sent a message, and any member can send any message. So a receiver takes an
//! epoch's write key only from the leaf that opened the epoch, and history only from the leaf that
//! invited it, while it is still at the epoch it joined. The first valid delivery stands: one that
//! disagrees with what is held is refused as a divergence, and never replaces it.

use openmls::prelude::tls_codec::{Serialize as _, VLBytes};
use openmls::prelude::{LeafNodeIndex, MlsMessageIn, MlsMessageOut, ProcessedMessageContent};
use openmls_traits::OpenMlsProvider as _;
use openmls_traits::crypto::OpenMlsCrypto as _;
use openmls_traits::storage::traits::HpkeKeyPair;
use openmls_traits::storage::{CURRENT_VERSION, Entity, StorageProvider as _};
use openmls_traits::types::{HpkeCiphertext, HpkePrivateKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::history::{HistoryHeads, PastEpoch, amk_commitment};
use super::identity::LeafIdentity;
use super::messages::{
    AlbumHistoryBundle, AlbumKeyDistribution, AmkHistoryEntry, MlsAppPayload, SealedWriteKey,
    WriteTierDistribution,
};
use super::{
    EpochState, OpenMlsAuthority, OpenMlsAuthorityError, PINNED_CIPHERSUITE, Result,
    describe_content, seed64,
};
use crate::crypto::keys::{AmkVersion, HybridSigningKey};
use crate::crypto::label::Label;

impl OpenMlsAuthority {
    // ── Sending ──────────────────────────────────────────────────────────────

    /// The keys of the epoch this member just opened: the receipt for its AMK, and its write key
    /// for the other writers.
    pub(super) fn deliver_epoch(&mut self, version: AmkVersion) -> Result<Vec<MlsMessageOut>> {
        Ok(vec![
            self.build_key_distribution(version)?,
            self.build_write_tier_distribution(version)?,
        ])
    }

    /// Build the steady-state [`AlbumKeyDistribution`] application message for `version`.
    pub(super) fn build_key_distribution(&mut self, version: AmkVersion) -> Result<MlsMessageOut> {
        let amk = self.amk(version).ok_or_else(|| {
            OpenMlsAuthorityError::Message(format!("no AMK for epoch {}", version.0))
        })?;
        self.create_app_message(&MlsAppPayload::KeyDistribution(AlbumKeyDistribution {
            amk_version: version.0,
            amk_bytes: amk,
        }))
    }

    /// Build the [`WriteTierDistribution`] of `version`: the private write key, sealed to the leaf
    /// of every other [writer](Self::writers). It travels as one message to the group, and a
    /// member who may not write finds nothing in it that it can open.
    pub(super) fn build_write_tier_distribution(
        &mut self,
        version: AmkVersion,
    ) -> Result<MlsMessageOut> {
        let seed = self
            .epochs
            .get(&version.0)
            .and_then(|e| e.write_tier_priv.as_ref())
            .ok_or_else(|| {
                OpenMlsAuthorityError::Message(format!(
                    "no write-tier private key held for epoch {}",
                    version.0
                ))
            })?
            .to_seed_bytes();
        let own = self.group.own_leaf_index();
        let sealed = self
            .writers()
            .into_iter()
            .filter(|leaf| *leaf != own)
            .map(|leaf| self.seal_write_key(leaf, version, &*seed))
            .collect::<Result<_>>()?;
        self.create_app_message(&MlsAppPayload::WriteTier(WriteTierDistribution {
            amk_version: version.0,
            sealed,
        }))
    }

    /// Build the joiner's [`AlbumHistoryBundle`]: every epoch below `current`, each with its AMK
    /// where the album's history policy opens it.
    pub(super) fn build_history_bundle(&mut self, current: AmkVersion) -> Result<MlsMessageOut> {
        let entitled = self.context.history_policy.entitled_range(current.0);
        let entries = (1..current.0)
            .map(|version| {
                let missing = || {
                    OpenMlsAuthorityError::Message(format!(
                        "this member does not hold the history of epoch {version}"
                    ))
                };
                let epoch = self.epochs.get(&version).ok_or_else(missing)?;
                Ok(AmkHistoryEntry {
                    amk_version: version,
                    write_tier_pub: epoch.write_tier_pub.clone(),
                    amk_commitment: epoch.amk_commitment,
                    amk_bytes: epoch.amk.filter(|_| entitled.contains(&version)),
                    closing: self.admissions.closing_of(version).ok_or_else(missing)?,
                })
            })
            .collect::<Result<_>>()?;
        self.create_app_message(&MlsAppPayload::History(AlbumHistoryBundle { entries }))
    }

    pub(super) fn create_app_message(&mut self, payload: &MlsAppPayload) -> Result<MlsMessageOut> {
        let bytes = Zeroizing::new(payload.to_bytes()?);
        self.group
            .create_message(&self.identity.provider, &self.identity.mls_signer, &bytes)
            .map_err(|e| OpenMlsAuthorityError::Message(format!("create app message: {e:?}")))
    }

    // ── Receiving ────────────────────────────────────────────────────────────

    /// Apply an in-band key-delivery application message — an [`AlbumKeyDistribution`] (a single
    /// epoch's AMK, flipping it from pending to present), a [`WriteTierDistribution`] (the epoch's
    /// write-tier private half, granting signing capability), or an [`AlbumHistoryBundle`] (a
    /// joiner's prior-epoch batch). This is the vehicle that closes the pending windows.
    ///
    /// # Errors
    ///
    /// [`OpenMlsAuthorityError::WrongSender`] when the message came from another leaf than the one
    /// that may send it, and [`OpenMlsAuthorityError::KeyDivergence`] when it disagrees with a key
    /// this member holds or was told of. Both are to be shown. Nothing changes on either.
    #[tracing::instrument(skip_all, fields(album_id = %self.album_id))]
    pub fn process_key_delivery(&mut self, message: MlsMessageIn) -> Result<()> {
        self.atomically(|group| group.take_key_delivery(message))
            .inspect_err(|error| {
                tracing::warn!(album_id = %self.album_id, epoch = self.ceiling, %error, "key delivery refused");
            })
    }

    fn take_key_delivery(&mut self, message: MlsMessageIn) -> Result<()> {
        let processed = self.open_message(message)?;
        let (_, sender) = self.sender_of(processed.sender())?;
        let app = match processed.into_content() {
            ProcessedMessageContent::ApplicationMessage(app) => app,
            other => {
                return Err(OpenMlsAuthorityError::UnexpectedMessage(format!(
                    "expected an application message, got {}",
                    describe_content(&other)
                )));
            }
        };
        match MlsAppPayload::from_bytes(&Zeroizing::new(app.into_bytes()))? {
            // A receipt: it is compared with this member's own export and carries no authority.
            MlsAppPayload::KeyDistribution(kd) => self.apply_key_distribution(&kd),
            MlsAppPayload::WriteTier(wt) => {
                require_sender(sender, self.opened_by, "the write key")?;
                self.apply_write_tier_distribution(&wt)
            }
            MlsAppPayload::History(bundle) => {
                // Every member receives it and only one that is joining is told anything by it.
                match self.joined.filter(|joined| joined.epoch == self.ceiling) {
                    Some(joined) => {
                        require_sender(sender, joined.invited_by, "the history")?;
                        self.apply_history(&bundle)
                    }
                    None => Ok(()),
                }
            }
            MlsAppPayload::Upgrade(_) => Err(OpenMlsAuthorityError::Upgrade(
                "upgrade intent must be processed via receive_upgrade_intent".into(),
            )),
        }
    }

    /// Apply a received [`AlbumKeyDistribution`]: mark the epoch's AMK present. The epoch must
    /// already be attested (its commit processed) — the pending window always closes *after* the
    /// commit that opened it — and the delivered bytes must match what this member derived.
    fn apply_key_distribution(&mut self, kd: &AlbumKeyDistribution) -> Result<()> {
        match self.epochs.get(&kd.amk_version) {
            Some(state) if state.amk == Some(kd.amk_bytes) => {
                self.amk_held.insert(kd.amk_version);
                Ok(())
            }
            Some(_) => Err(OpenMlsAuthorityError::KeyDivergence(kd.amk_version)),
            None => Err(OpenMlsAuthorityError::Message(format!(
                "AMK delivery for unattested epoch {} (commit not yet processed)",
                kd.amk_version
            ))),
        }
    }

    /// Apply a received [`WriteTierDistribution`] of the current epoch: open the copy sealed to
    /// this device and install it, granting signing capability. It must derive exactly the public
    /// key the album context attests. A member who may not write has no copy and takes nothing.
    fn apply_write_tier_distribution(&mut self, wt: &WriteTierDistribution) -> Result<()> {
        if wt.amk_version != self.ceiling {
            return Err(OpenMlsAuthorityError::Message(format!(
                "write-tier delivery for epoch {} at epoch {}",
                wt.amk_version, self.ceiling
            )));
        }
        if !self.context.can_write(self.identity.user_id) {
            tracing::trace!(album_id = %self.album_id, epoch = self.ceiling, "write key delivered to the writers; this member is none");
            return Ok(());
        }
        let own = self.group.own_leaf_index();
        let sealed = wt
            .sealed
            .iter()
            .find(|sealed| sealed.leaf == own.u32())
            .ok_or_else(|| {
                OpenMlsAuthorityError::Message(format!(
                    "the write key of epoch {} was not sealed to this writer",
                    wt.amk_version
                ))
            })?;
        let key = HybridSigningKey::from_seed64(&*self.open_write_key(sealed, wt.amk_version)?);
        let state = self.epochs.get_mut(&wt.amk_version).ok_or_else(|| {
            OpenMlsAuthorityError::Message(format!("no state for epoch {}", wt.amk_version))
        })?;
        if state.write_tier_pub != key.verifying_key() {
            return Err(OpenMlsAuthorityError::KeyDivergence(wt.amk_version));
        }
        state.write_tier_priv = Some(key);
        Ok(())
    }

    /// Apply the inviter's [`AlbumHistoryBundle`]: install the read-only state of every epoch
    /// before the one this member joined at. The bundle is checked against the history the album
    /// context commits to, and all of it is taken or none.
    fn apply_history(&mut self, bundle: &AlbumHistoryBundle) -> Result<()> {
        let refused = |why: String| Err(OpenMlsAuthorityError::History(why));
        let entitled = self.context.history_policy.entitled_range(self.ceiling);
        let mut heads = HistoryHeads::genesis();
        let mut expected = 1;
        for entry in &bundle.entries {
            let version = entry.amk_version;
            if version != expected {
                return refused(format!("epoch {version} stands where {expected} belongs"));
            }
            expected += 1;
            if let Some(amk) = &entry.amk_bytes {
                if !entitled.contains(&version) {
                    return refused(format!(
                        "the album's policy withholds the AMK of epoch {version}"
                    ));
                }
                if amk_commitment(self.album_id, version, amk) != entry.amk_commitment {
                    return refused(format!(
                        "the AMK of epoch {version} is not the one committed to"
                    ));
                }
            }
            heads = heads.extended(
                self.album_id,
                &PastEpoch {
                    version,
                    write_tier_pub: &entry.write_tier_pub,
                    amk_commitment: entry.amk_commitment,
                    closing: entry.closing,
                },
            );
        }
        if expected != self.ceiling || heads != self.context.history {
            return refused("it is not the history the album context commits to".into());
        }
        // Committed to by the group, so an epoch this member holds already is the same one.
        for entry in &bundle.entries {
            let version = entry.amk_version;
            let state = self.epochs.entry(version).or_insert_with(|| EpochState {
                write_tier_pub: entry.write_tier_pub.clone(),
                write_tier_priv: None,
                amk: None,
                amk_commitment: entry.amk_commitment,
            });
            if entry.amk_bytes.is_some() {
                state.amk = entry.amk_bytes;
                self.amk_held.insert(version);
            }
            self.admissions.note_closed(version, entry.closing);
        }
        Ok(())
    }

    // ── Sealing to a leaf ────────────────────────────────────────────────────

    /// MLS's `EncryptWithLabel` of an epoch's write key to one leaf's encryption key.
    fn seal_write_key(
        &self,
        leaf: LeafNodeIndex,
        version: AmkVersion,
        seed: &[u8],
    ) -> Result<SealedWriteKey> {
        let member = self.group.member_at(leaf).ok_or_else(|| {
            OpenMlsAuthorityError::Message(format!("no member at leaf {}", leaf.u32()))
        })?;
        let HpkeCiphertext {
            kem_output,
            ciphertext,
        } = self
            .identity
            .provider
            .crypto()
            .hpke_seal(
                PINNED_CIPHERSUITE.hpke_config(),
                &member.encryption_key,
                &self.write_key_context(version.0)?,
                &[],
                seed,
            )
            .map_err(|e| OpenMlsAuthorityError::Message(format!("seal the write key: {e:?}")))?;
        Ok(SealedWriteKey {
            leaf: leaf.u32(),
            kem_output: kem_output.into(),
            ciphertext: ciphertext.into(),
        })
    }

    fn open_write_key(
        &self,
        sealed: &SealedWriteKey,
        version: u32,
    ) -> Result<Zeroizing<[u8; super::WRITE_TIER_SEED_LEN]>> {
        let opened = self
            .identity
            .provider
            .crypto()
            .hpke_open(
                PINNED_CIPHERSUITE.hpke_config(),
                &HpkeCiphertext {
                    kem_output: sealed.kem_output.clone().into(),
                    ciphertext: sealed.ciphertext.clone().into(),
                },
                &self.own_leaf_private_key()?,
                &self.write_key_context(version)?,
                &[],
            )
            .map_err(|e| OpenMlsAuthorityError::Message(format!("open the write key: {e:?}")))?;
        seed64(&Zeroizing::new(opened))
    }

    /// The HPKE `info` of RFC 9420's `EncryptWithLabel` (section 5.1.3): the label and then the
    /// context, `album_id || amk_version`, each behind its length.
    fn write_key_context(&self, version: u32) -> Result<Vec<u8>> {
        let label = format!("MLS 1.0 {}", Label::MlsWriteTier.as_str()).into_bytes();
        let context = [&self.album_id.as_bytes()[..], &version.to_be_bytes()].concat();
        let mut info = Vec::new();
        for field in [label, context] {
            VLBytes::from(field)
                .tls_serialize(&mut info)
                .map_err(|e| OpenMlsAuthorityError::Message(format!("encode context: {e}")))?;
        }
        Ok(info)
    }

    /// The private half of this device's leaf encryption key. OpenMLS keeps it in the storage it
    /// writes and has no accessor for it, so it is read from there.
    fn own_leaf_private_key(&self) -> Result<Vec<u8>> {
        let own = self.group.own_leaf_index();
        let public = self
            .group
            .member_at(own)
            .ok_or_else(|| OpenMlsAuthorityError::Message("this device has no leaf".into()))?
            .encryption_key;
        let pairs: Vec<StoredKeyPair> = self
            .identity
            .provider
            .storage()
            .encryption_epoch_key_pairs(self.group.group_id(), &self.group.epoch(), own.u32())
            .map_err(|e| OpenMlsAuthorityError::Persist(format!("leaf key pairs: {e:?}")))?;
        pairs
            .into_iter()
            .find(|pair| pair.public_key.key.as_slice() == public)
            .map(|pair| pair.private_key.key.to_vec())
            .ok_or_else(|| {
                OpenMlsAuthorityError::Persist("the leaf's private key is not in storage".into())
            })
    }
}

/// Refuse a delivery that came from another device than the one entitled to send it.
fn require_sender(sender: LeafIdentity, entitled: LeafIdentity, what: &str) -> Result<()> {
    if entitled == sender {
        return Ok(());
    }
    Err(OpenMlsAuthorityError::WrongSender(format!(
        "{what} came from device {}",
        sender.device_id
    )))
}

/// OpenMLS's stored form of a leaf's or a parent's HPKE key pair.
#[derive(Serialize, Deserialize)]
struct StoredKeyPair {
    public_key: StoredKey<VLBytes>,
    private_key: StoredKey<HpkePrivateKey>,
}

#[derive(Serialize, Deserialize)]
struct StoredKey<K> {
    key: K,
}

impl Entity<CURRENT_VERSION> for StoredKeyPair {}
impl HpkeKeyPair<CURRENT_VERSION> for StoredKeyPair {}

#[cfg(test)]
mod tests;
