//! Sealing a new asset, signing it, and the check of the result.
//!
//! Nothing is signed unless the sealed bytes open to the original and the original is what was read, and
//! the original is flushed by then. The order is that of the design: the original, the signed sidecar,
//! the sealed metadata, the manifest over both, the chain. What was signed is verified as any reader of it
//! will, and only then returned.
//!
//! Sealing an import writes no byte to a file of the library. [`Tee`] does where its caller gives it a
//! `copy`: a guest drop that is taken in (`lifecycle/drops.rs`) has its plaintext written so, into the
//! staged file that becomes the original.

use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use capsule_core::crypto::encryption::{
    AssetEncryption, RekeyStreamError, Spent, blob_ciphertext_hash, blob_commitment,
    encrypt_asset_rekey_stream, seal_metadata_blob,
};
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore, ProvenanceChain, ProvenanceRecord,
};
use capsule_core::crypto::verify_asset::{
    MetadataBinding, VerifyOutcome, verify_asset_hashed, verify_metadata_binding,
};
use capsule_core::sidecar::sidecar_v1::SidecarV1;
use uuid::Uuid;

use super::super::{LifecycleError, Result, Workspace, now_rfc3339};
use super::write::{Over, Staged, StagedOriginal};
use crate::import::relocate::HeldOpen;
use crate::import::relocate::steps::{Step, reach};
use crate::import::staging::Kept;

/// The plaintext on its way into the encryptor: hashed as it passes and, when the caller stages
/// a copy, copied into the staged library file (reseal stages none, so `copy` is `None`) — so
/// one read of the source yields the signed `hash`, the ciphertext address and any library copy,
/// and holds one STREAM chunk at a time.
pub(in crate::lifecycle) struct Tee<R> {
    pub(in crate::lifecycle) inner: R,
    pub(in crate::lifecycle) hasher: Sha256Hasher,
    pub(in crate::lifecycle) copy: Option<fs::File>,
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let passed = &buf[..n];
        self.hasher.update(passed);
        if let Some(copy) = self.copy.as_mut() {
            copy.write_all(passed)?;
        }
        Ok(n)
    }
}

/// The plaintext of an import while it is sealed, and how it becomes the library's original.
pub(super) enum SealedFrom {
    /// A copy in staging, which is renamed into place, or removed where the import fails.
    Copy(StagedOriginal, fs::File),
    /// The source file itself, held open from here until it is in the library. Where the import
    /// fails it is only closed.
    InPlace(HeldOpen),
}

impl SealedFrom {
    /// Open `kept` for the asset whose original is to be at `media_path`.
    pub(super) fn open(kept: Kept, media_path: &Path) -> Result<Self> {
        let kept_path = kept.path().to_path_buf();
        let failed =
            |e: io::Error| LifecycleError::Io(format!("open {}: {e}", kept_path.display()));
        match kept {
            Kept::Copy(copy) => {
                let tmp = copy.into_path();
                let staged = StagedOriginal(Some(Staged {
                    tmp: tmp.clone(),
                    target: media_path.to_path_buf(),
                    over: Over::Nothing,
                }));
                // Writable, because Windows flushes no other handle.
                let file = fs::File::options().read(true).write(true).open(&tmp);
                Ok(Self::Copy(staged, file.map_err(failed)?))
            }
            // Read only, because the file may be marked so, and nothing here writes to it.
            Kept::InPlace(file) => match file.open().map_err(failed)? {
                Some(held) => Ok(Self::InPlace(held)),
                None => Err(LifecycleError::SourceChanged(kept_path)),
            },
        }
    }

    fn file(&self) -> &fs::File {
        match self {
            Self::Copy(_, file) => file,
            Self::InPlace(held) => &held.file,
        }
    }

    /// Put the bytes on disk.
    fn flush(&self) -> io::Result<()> {
        if matches!(self, Self::InPlace(_)) {
            reach(Step::Flush)?;
        }
        self.file().sync_all()
    }

    /// Why nothing is signed when the bytes that were sealed are not those that were read.
    fn mismatch(&self, asset_id: Uuid) -> LifecycleError {
        match self {
            Self::Copy(..) => LifecycleError::OriginalMismatch(asset_id),
            Self::InPlace(held) => LifecycleError::SourceChanged(held.path().to_path_buf()),
        }
    }
}

/// Encrypt the `original` of `asset_id`, read from `src`, under `amk`, the key of `epoch`, and flush it.
/// Returns what its manifest signs and the hash of its bytes.
///
/// # Errors
///
/// The sealed bytes do not open to the original, or the original is not the bytes of `read_hash`, which
/// the duplicate check and the pixels were of. Nothing is to be signed then.
pub(super) fn seal_original(
    original: &SealedFrom,
    amk: &Amk,
    epoch: u32,
    asset_id: Uuid,
    src: &Path,
    read_hash: Hash32,
) -> Result<(AssetEncryption, Hash32)> {
    let mut tee = Tee {
        inner: original.file(),
        hasher: Sha256Hasher::new(),
        copy: None,
    };
    // First write: draw a fresh nonce prefix and derive the folded file key together
    // (nothing to replace on a create).
    //
    // **Before** the derivatives, and that ordering is load-bearing: the `original`
    // sentinel is a signed *reference* to this blob, so it commits to this ciphertext's
    // address and this nonce prefix, neither of which exists until now.
    //
    // The ciphertext goes to a sink: the manifest commits to its address, which the
    // encryptor hashes as the chunks pass, and an upload re-derives it from the library
    // copy and the recorded prefix.
    let mut spent = Spent::new(AmkVersion(epoch));
    let sealed = encrypt_asset_rekey_stream(amk, &asset_id, &mut tee, io::sink(), &mut spent)
        .map_err(|e| match e {
            RekeyStreamError::Crypto(e) => LifecycleError::Crypto(e),
            RekeyStreamError::Stream(e) => {
                LifecycleError::Io(format!("encrypt {}: {e}", src.display()))
            }
        })?;
    let plaintext_hash = tee.hasher.finalize();
    // What the sealed bytes open to is what was read, or nothing is signed.
    if sealed.opened != plaintext_hash {
        tracing::error!(%asset_id, "import: the sealed original does not open to its source; refusing");
        return Err(LifecycleError::Crypto(
            capsule_core::crypto::CryptoError::SealedBad,
        ));
    }
    // The duplicate check and the pixels were of the bytes read from the source.
    if plaintext_hash != read_hash {
        tracing::error!(%asset_id, "import: the file to be kept is not what was read; refusing");
        return Err(original.mismatch(asset_id));
    }
    let enc = sealed.encryption;
    // Fsynced before the rename can publish it: the library copy is what a Move source is
    // checked against before it is deleted, so it must be on disk rather than in the page cache.
    original
        .flush()
        .map_err(|e| LifecycleError::Io(format!("fsync the original of {asset_id}: {e}")))?;
    tracing::debug!(
        asset_id = %asset_id,
        plaintext_size = enc.plaintext_size,
        "import: original encrypted"
    );
    Ok((enc, plaintext_hash))
}

/// The signed half of a new asset, which has verified.
pub(super) struct SignedCreate {
    pub(super) sidecar: SidecarV1,
    pub(super) metadata_blob: Vec<u8>,
    pub(super) chain: ProvenanceChain,
}

impl Workspace {
    /// Sign the `sidecar` of a new asset in `album_id`, seal it, sign the create manifest over it and
    /// `enc`, and verify the result as any reader of it will.
    ///
    /// # Errors
    ///
    /// What was signed does not verify, or the sealed metadata is not bound to it. Nothing was written.
    pub(super) fn sign_create(
        &self,
        album_id: Uuid,
        amk: &Amk,
        enc: &AssetEncryption,
        mut sidecar: SidecarV1,
    ) -> Result<SignedCreate> {
        let asset_id = sidecar.uuid;
        let album = self.album(&album_id)?;
        let epoch = album.current_epoch;
        sidecar.sign(self.author(), self.device_signer.as_ref())?;

        // (3) Seal the sidecar into the metadata blob (fresh nonce folded into the blob key;
        // nothing to replace on a create); compute its content hash.
        let (metadata_blob, blob_key) = seal_metadata_blob(
            amk,
            &asset_id,
            &sidecar.to_canonical_vec(),
            &mut Spent::new(AmkVersion(epoch)),
        )?;
        let metadata_blob_hash = blob_ciphertext_hash(&metadata_blob);

        // (4) Build + sign the manifest with `prior_provenance_hash = H` (None) and the
        // `metadata_blob_hash` from (3); append it as the new chain head.
        let core = ManifestCore {
            version: ASSET_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            file_id: asset_id,
            album_id,
            amk_version: AmkVersion(epoch),
            ciphertext_hash: enc.ciphertext_hash,
            plaintext_size: enc.plaintext_size,
            chunk_size: enc.chunk_size,
            nonce_prefix: enc.nonce_prefix,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
            key_mode: KeyMode::Derived,
            wrapped_file_key: None,
            key_epoch: None,
            sealed_epoch: None,
            departed: None,
            metadata_blob_hash: Some(metadata_blob_hash),
            metadata_key_commitment: blob_commitment(&metadata_blob),
            created_by_user: self.account.user_id,
            created_by_device: self.account.device.device_id,
            client_version: self.client_version.clone(),
            timestamp: now_rfc3339(),
            action: Action::Create,
            prior_provenance_hash: None,
            upgraded_from: None,
            checkpoint: None,
            unknown: Default::default(),
            retention_until: None,
        };
        let manifest = core.sign(self.device_signer.as_ref(), album.write_tier_signer()?)?;

        let mut chain = ProvenanceChain::new();
        chain
            .append(ProvenanceRecord::new(asset_id, manifest.clone(), None))
            .map_err(|e| LifecycleError::Cbor(format!("chain: {e}")))?;

        // Self-check: the asset must verify through the one chokepoint, and the sealed metadata
        // blob must round-trip to the signed sidecar and the committed hash, before we accept it.
        let authority = self.authority(&album_id)?;
        // Over the address the encryptor computed from every chunk it produced: the ciphertext
        // itself was never held.
        let outcome = verify_asset_hashed(
            &manifest,
            &enc.ciphertext_hash,
            &self.directory,
            authority,
            None,
        );
        if outcome != VerifyOutcome::Accept {
            return Err(LifecycleError::SelfVerify(outcome));
        }
        let binding = verify_metadata_binding(
            &manifest,
            &metadata_blob,
            &blob_key,
            &sidecar.to_canonical_vec(),
        );
        if binding != MetadataBinding::Bound {
            return Err(LifecycleError::MetadataUnbound(binding));
        }
        Ok(SignedCreate {
            sidecar,
            metadata_blob,
            chain,
        })
    }
}
