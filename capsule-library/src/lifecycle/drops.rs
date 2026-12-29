//! Guest (web-upload) drops: issuing upload links, staging sealed drops, and adopting them
//! in place. The only `lifecycle` file that reaches [`capsule_core::drop`].

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use capsule_core::crypto::encryption::{
    AssetEncryption, PlaintextReader, Spent, StreamError, blob_ciphertext_hash, blob_commitment,
    rederive_asset, seal_file_key, seal_metadata_blob,
};
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};
use capsule_core::crypto::keys::{Amk, AmkVersion, DekKeypair, SealedSecret, SealedSecretKind};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore, ProvenanceChain, ProvenanceRecord,
    WrappedFileKey,
};
use capsule_core::crypto::verify_asset::{
    MetadataBinding, VerifyOutcome, verify_asset_hashed, verify_metadata_binding,
};
// The `UploadLinkIssuer` / `DropAdopter` traits are referenced by full path in their impl
// headers below and pulled into scope locally at their (UFCS) call sites — keeping them out
// of module scope avoids a `create_link`/`revoke_link` name clash with `ShareLinkIssuer`.
use capsule_core::drop::{
    AdoptedDrop, DropDescriptor, DropError, DropId, LinkCaps, OpenedDropKey, PassphraseVerifier,
    PendingDrop, SealedDrop, UploadLink, UploadLinkId, generate_opaque_id as generate_drop_id,
    open_drop_key,
};
use capsule_core::media::StillFormat;
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::clean_file_name;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use uuid::Uuid;

use super::derivatives::{DecodedStill, PreparedStill, StillSource, decode_still};
use super::import::{MAX_HELD_STILL_BYTES, OriginalOwner, StagedOriginal, Tee, read_head};
use super::{AssetState, Workspace, now_rfc3339};
use crate::exif::ExifExtract;

/// One upload link this session knows, issued here or read back from the server
/// ([`Workspace::restore_upload_link`]). The Drop Key's private half is in it **sealed** under the
/// account master key, so it never sits in the clear; the server holds the same sealed bytes.
pub(super) struct IssuedLink {
    link: UploadLink,
    /// RFC 3339 issuance time.
    created_at: String,
    /// Set once revoked; the serve path then refuses the link.
    revoked_at: Option<String>,
}

/// One pending drop staged in the owner's inbox: the guest's unsigned descriptor, the sealed
/// ciphertext (the server-held blob, referenced in place on adoption), and the link it
/// arrived through (so adoption can unwrap the right Drop Key).
pub(super) struct InboxEntry {
    descriptor: DropDescriptor,
    ciphertext: StagedCiphertext,
    via_link: UploadLinkId,
    received_at: String,
}

/// A drop's ciphertext, in a file in the library's staging directory. It lives as long as its
/// inbox row: dropped (adopted, discarded, or the workspace closed) it removes the file, and the
/// next open scrubs what a crash left.
struct StagedCiphertext(PathBuf);

impl StagedCiphertext {
    /// Spool `ciphertext` into `staging`, one buffer at a time.
    fn spool(staging: &Path, drop: DropId, ciphertext: &mut dyn Read) -> io::Result<Self> {
        fs::create_dir_all(staging)?;
        let path = staging.join(format!("{}.drop", drop.0.simple()));
        let mut file = fs::File::create_new(&path)?;
        // From here on a failure removes the file.
        let staged = Self(path);
        let bytes = io::copy(ciphertext, &mut file)?;
        tracing::debug!(drop_id = %drop.0, bytes, "drop: ciphertext staged");
        Ok(staged)
    }
}

impl Drop for StagedCiphertext {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "drop: a staged ciphertext was not removed");
        }
    }
}

/// What one pass over a staged drop established.
struct OpenedDrop {
    /// The canonical encryption of the plaintext under the guest's key: the staged bytes' own.
    canonical: AssetEncryption,
    plaintext_hash: Hash32,
    /// The staged plaintext: the whole of a still the decoder will take, else only its head.
    still: Vec<u8>,
    /// The plaintext at the asset's `{media}.tmp`, fsynced, removed unless it is committed.
    original: StagedOriginal,
}

/// The longest file extension an adopted drop's media path may carry.
const MAX_ADOPTED_EXT_LEN: usize = 10;

/// The on-disk extension of an adopted drop, from the guest's file name.
///
/// The name is guest-supplied and unverified, and the extension becomes part of a library
/// path, so it is admitted only as a short run of ASCII alphanumerics (lowercased); anything
/// else — no name, no extension, a separator, a dot-only or overlong suffix — is `bin`, the
/// same fallback an extensionless import gets. The extension is a filing hint only: the
/// sidecar's `content_type` and the signed hash are what describe the bytes.
fn adopted_extension(filename: Option<&str>) -> String {
    filename
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext)
        .filter(|ext| {
            !ext.is_empty()
                && ext.len() <= MAX_ADOPTED_EXT_LEN
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map_or_else(|| "bin".to_string(), str::to_ascii_lowercase)
}

/// Why a drop that decrypts is still refused.
const NOT_CANONICAL: &str = "staged drop is not the canonical encryption of its plaintext";

impl Workspace {
    /// The public (fragment) half of an issued upload link, if this workspace issued it.
    /// Exposed for tests and clients rebuilding the `.../u/{opaque-id}#{drop_pubkey}` URL.
    pub fn upload_link_pubkey(&self, link: &UploadLinkId) -> Option<&[u8]> {
        self.upload_links
            .get(link)
            .map(|l| l.link.drop_pubkey.as_slice())
    }

    /// Take back a link this account issued, in an earlier session or on another device, from the
    /// record the server keeps of it, so that what arrived through it can be opened. The caller
    /// passes the [`SealedSecret`] the server returned for `link`; one that is not that link's own
    /// Drop Key, sealed by this account, is refused.
    ///
    /// The passphrase gate does not come back: only the guest's side of it needs the salt.
    ///
    /// # Errors
    ///
    /// [`DropError::Crypto`] when the sealed key does not open as `link`'s.
    pub fn restore_upload_link(
        &mut self,
        link: UploadLinkId,
        sealed_drop_key: SealedSecret,
        caps: LinkCaps,
        created_at: String,
        revoked_at: Option<String>,
    ) -> std::result::Result<(), DropError> {
        let drop_key = self.open_drop_key_seed(link, &sealed_drop_key)?;
        tracing::debug!(link = %link.to_hex(), revoked = revoked_at.is_some(), "drop: link restored");
        self.upload_links.insert(
            link,
            IssuedLink {
                link: UploadLink {
                    link_id: link,
                    drop_pubkey: drop_key.public_bytes(),
                    sealed_drop_key,
                    caps,
                    passphrase: None,
                },
                created_at,
                revoked_at,
            },
        );
        Ok(())
    }

    /// The name a guest gave the file `descriptor` names, sealed to the Drop Key of `link`, or
    /// `None` when they gave none. It is untrusted text. An error says the drop does not open, so
    /// it cannot be adopted.
    ///
    /// # Errors
    ///
    /// [`DropError::NotFound`] for a link this session does not know
    /// ([`restore_upload_link`](Self::restore_upload_link)), and [`DropError::Crypto`] when the
    /// drop's key does not open.
    pub fn drop_filename(
        &self,
        link: UploadLinkId,
        descriptor: &DropDescriptor,
    ) -> std::result::Result<Option<String>, DropError> {
        let key = self.drop_keypair(&link)?;
        Ok(open_drop_key(&key, link, descriptor)?.filename)
    }

    /// The asset this library made of the drop whose sealed bytes hash to `ciphertext`, if it
    /// adopted it. An adoption the server never confirmed is repeated with this asset and not made
    /// again: every sealing has a hash of its own, so nothing but that drop has this one.
    pub fn adopted_asset(&self, ciphertext: &Hash32) -> Option<Uuid> {
        self.assets.iter().find_map(|(id, asset)| {
            let create = &asset.chain.records().first()?.manifest.core;
            (create.key_mode == KeyMode::Wrapped && create.ciphertext_hash == *ciphertext)
                .then_some(*id)
        })
    }

    /// The optional Argon2id write-abuse verifier of an issued link — the record the serve
    /// path consults to gate a drop-session on passphrase possession.
    pub fn upload_link_passphrase(&self, link: &UploadLinkId) -> Option<&PassphraseVerifier> {
        self.upload_links
            .get(link)
            .and_then(|l| l.link.passphrase.as_ref())
    }

    /// RFC 3339 issuance time of an issued upload link.
    pub fn upload_link_created_at(&self, link: &UploadLinkId) -> Option<&str> {
        self.upload_links.get(link).map(|l| l.created_at.as_str())
    }

    /// Whether an issued upload link is still live at `now` (not revoked, not past expiry).
    pub fn upload_link_is_live(&self, link: &UploadLinkId, now: jiff::Timestamp) -> bool {
        self.upload_links.get(link).is_some_and(|l| {
            l.revoked_at.is_none()
                && l.link
                    .caps
                    .expires_at
                    .as_ref()
                    .is_none_or(|ts| ts.parse::<jiff::Timestamp>().is_ok_and(|exp| now < exp))
        })
    }

    /// Stage a guest's [`SealedDrop`] into this owner's inbox, modeling the server's stage
    /// step so the offline core can drive the full seal → stage → adopt path. Refuses
    /// a drop through an unknown or revoked link (a fail-closed stand-in for the serve
    /// path's cap/quota checks). Returns the new inbox drop id.
    pub fn receive_drop(
        &mut self,
        via_link: UploadLinkId,
        sealed: SealedDrop,
    ) -> std::result::Result<DropId, DropError> {
        self.receive_drop_from(
            via_link,
            sealed.descriptor,
            &mut sealed.ciphertext.as_slice(),
        )
    }

    /// [`receive_drop`](Self::receive_drop) over a ciphertext that is read rather than held: it
    /// is spooled to the library's staging directory, still sealed, until it is adopted or
    /// discarded.
    pub fn receive_drop_from(
        &mut self,
        via_link: UploadLinkId,
        descriptor: DropDescriptor,
        ciphertext: &mut dyn Read,
    ) -> std::result::Result<DropId, DropError> {
        let link = self
            .upload_links
            .get(&via_link)
            .ok_or(DropError::NotFound)?;
        if link.revoked_at.is_some() {
            return Err(DropError::LinkRefused("link revoked"));
        }
        let drop_id = DropId(Uuid::now_v7());
        let staging = self.root.join(".library").join("staging");
        let ciphertext = StagedCiphertext::spool(&staging, drop_id, ciphertext)
            .map_err(|e| DropError::Register(format!("staging the drop: {e}")))?;
        self.inbox.insert(
            drop_id,
            InboxEntry {
                descriptor,
                ciphertext,
                via_link,
                received_at: now_rfc3339(),
            },
        );
        Ok(drop_id)
    }

    /// Check a staged drop and stage its plaintext, in one pass that holds a few STREAM chunks:
    /// the ciphertext is hashed and decrypted as it is read, and the plaintext is hashed, copied
    /// to `{media}.tmp` and encrypted again as it comes out.
    ///
    /// The library keeps the plaintext and regenerates the ciphertext from it (`verify`,
    /// `upload_bundle`), so the staged bytes must be exactly the canonical re-encryption under K
    /// and the descriptor's nonce prefix. STREAM decryption alone admits encodings that do not
    /// round-trip (a trailing empty last chunk on a chunk-multiple plaintext), and the
    /// descriptor's sizes are guest-asserted; either would register an asset that then fails its
    /// own `verify` and can never be pushed. The two ciphertexts are compared by their SHA-256.
    ///
    /// On any error the staged plaintext is removed.
    fn open_staged_drop(
        &self,
        drop: DropId,
        entry: &InboxEntry,
        file_key: &[u8; 32],
        (capture_utc, asset_id, ext): (i64, Uuid, &str),
    ) -> std::result::Result<OpenedDrop, DropError> {
        let descriptor = &entry.descriptor;
        let io_failure = |e: io::Error| DropError::Register(format!("opening the drop: {e}"));
        let staged = fs::File::open(&entry.ciphertext.0).map_err(io_failure)?;
        let (original, file) = self
            .stage_original(capture_utc, asset_id, ext)
            .map_err(|e| DropError::Register(e.to_string()))?;

        let mut ciphertext = Tee {
            inner: staged,
            hasher: Sha256Hasher::new(),
            copy: None,
        };
        let mut plaintext = Tee {
            inner: PlaintextReader::new(file_key, &descriptor.stream_id(), &mut ciphertext),
            hasher: Sha256Hasher::new(),
            copy: Some(file),
        };
        let canonical = rederive_asset(
            file_key,
            descriptor.stream_id(),
            &descriptor.ciphertext_hash,
            &mut plaintext,
            io::sink(),
        )
        .map_err(|error| match error {
            StreamError::NotTheRecorded => {
                tracing::warn!(drop_id = %drop.0, "refusing a non-canonical guest drop");
                DropError::Crypto(NOT_CANONICAL)
            }
            StreamError::Io(e) if e.kind() != io::ErrorKind::InvalidData => io_failure(e),
            _ => DropError::Crypto("staged drop ciphertext failed to decrypt"),
        })?;
        let Tee { hasher, copy, .. } = plaintext;
        let plaintext_hash = hasher.finalize();
        let staged_hash = ciphertext.hasher.finalize();
        if canonical.ciphertext_hash != staged_hash
            || canonical.plaintext_size != descriptor.plaintext_size
            || canonical.chunk_size != descriptor.chunk_size
        {
            tracing::warn!(
                drop_id = %drop.0,
                staged = %staged_hash.to_hex(),
                canonical = %canonical.ciphertext_hash.to_hex(),
                declared_plaintext_size = descriptor.plaintext_size,
                plaintext_len = canonical.plaintext_size,
                "refusing a non-canonical guest drop"
            );
            return Err(DropError::Crypto(NOT_CANONICAL));
        }

        let mut file = copy.expect("the copy was given above");
        file.sync_all().map_err(io_failure)?;
        // As an import: a still the decoder takes is held, anything else is known by its head.
        file.seek(SeekFrom::Start(0)).map_err(io_failure)?;
        let mut still = read_head(&mut file).map_err(io_failure)?;
        let decodable = StillFormat::detect(&still, ext).is_some_and(StillFormat::is_decodable);
        if decodable && canonical.plaintext_size <= MAX_HELD_STILL_BYTES {
            still.clear();
            file.read_to_end(&mut still).map_err(io_failure)?;
        }
        tracing::debug!(
            drop_id = %drop.0,
            asset_id = %asset_id,
            plaintext_size = canonical.plaintext_size,
            held_bytes = still.len(),
            "adoption: drop decrypted, checked and staged in one pass"
        );
        Ok(OpenedDrop {
            canonical,
            plaintext_hash,
            still,
            original,
        })
    }

    /// Recover the Drop Key keypair for a link this session knows.
    fn drop_keypair(&self, link: &UploadLinkId) -> std::result::Result<DekKeypair, DropError> {
        let issued = self.upload_links.get(link).ok_or(DropError::NotFound)?;
        self.open_drop_key_seed(*link, &issued.link.sealed_drop_key)
    }

    /// Open the sealed private half of `link`'s Drop Key.
    fn open_drop_key_seed(
        &self,
        link: UploadLinkId,
        sealed: &SealedSecret,
    ) -> std::result::Result<DekKeypair, DropError> {
        // A link outlives the master key it was made under, and its sealed key never changes.
        let before = self.account.replaced.masters.iter().rev();
        let id = Uuid::from_bytes(link.0);
        let seed = std::iter::once(&self.account.master)
            .chain(before)
            .find_map(|master| sealed.open(master, SealedSecretKind::DropKey, id).ok())
            .ok_or(DropError::Crypto("sealed drop key does not open"))?;
        let seed: [u8; 32] = seed
            .as_slice()
            .try_into()
            .map_err(|_| DropError::Crypto("drop key seed wrong length"))?;
        Ok(DekKeypair::from_seed(&seed))
    }
}

impl capsule_core::drop::UploadLinkIssuer for Workspace {
    /// Provision an upload link: mint a fresh [Drop Key](capsule_core::crypto::keys::DekKeypair)
    /// (X-Wing KEM), draw a 128-bit opaque id, seal the private half for that id under the
    /// account master key, derive the optional Argon2id write-abuse verifier, and record the
    /// link for revocation. The caller provisions the link on the server with the sealed private
    /// half, so every device of the account can open what arrives. The public half is returned
    /// for the URL fragment and never sent to the server. SSoT: [Web Upload].
    ///
    /// [Web Upload]: https://docs/design/web-upload/
    fn create_link(
        &mut self,
        caps: LinkCaps,
        passphrase: Option<&str>,
    ) -> std::result::Result<UploadLink, DropError> {
        let drop_key = DekKeypair::generate();
        let passphrase = passphrase
            .map(|pw| PassphraseVerifier::derive(pw, self.argon2_params))
            .transpose()?;
        let link_id = UploadLinkId(generate_drop_id());
        let link = UploadLink {
            link_id,
            drop_pubkey: drop_key.public_bytes(),
            sealed_drop_key: SealedSecret::seal(
                &self.account.master,
                SealedSecretKind::DropKey,
                Uuid::from_bytes(link_id.0),
                drop_key.to_seed_bytes().as_slice(),
            ),
            caps,
            passphrase,
        };
        self.upload_links.insert(
            link_id,
            IssuedLink {
                link: link.clone(),
                created_at: now_rfc3339(),
                revoked_at: None,
            },
        );
        Ok(link)
    }

    /// Revoke a link; the serve path refuses it within its fail-closed cache window.
    /// Revoking an unknown link is [`DropError::NotFound`]; re-revocation keeps the original
    /// timestamp (idempotent).
    fn revoke_link(&mut self, link: UploadLinkId) -> std::result::Result<(), DropError> {
        let issued = self
            .upload_links
            .get_mut(&link)
            .ok_or(DropError::NotFound)?;
        if issued.revoked_at.is_none() {
            issued.revoked_at = Some(now_rfc3339());
        }
        Ok(())
    }
}

impl capsule_core::drop::DropAdopter for Workspace {
    /// This owner's pending drops, newest-arrival order unspecified.
    fn list_inbox(&self) -> std::result::Result<Vec<PendingDrop>, DropError> {
        Ok(self
            .inbox
            .iter()
            .map(|(drop_id, e)| PendingDrop {
                drop_id: *drop_id,
                filename: self
                    .drop_keypair(&e.via_link)
                    .and_then(|key| open_drop_key(&key, e.via_link, &e.descriptor))
                    .ok()
                    .and_then(|opened| opened.filename),
                descriptor: e.descriptor.clone(),
                via_link: e.via_link,
                received_at: e.received_at.clone(),
            })
            .collect())
    }

    /// Adopt a pending drop into `album_id` **in place** (no byte re-upload): decapsulate the
    /// guest-chosen `K`, run the import's still pipeline over the plaintext (`prepare_still`:
    /// header-derived `content_type`, pixel dimensions, LQIP, signed thumbnail derivatives —
    /// never fatal over pixels, reported in [`AdoptedDrop::derivatives`]), rewrap `K` under
    /// the album AMK (`asset-keywrap/v1`), author + sign a `create` manifest with `key_mode = wrapped` whose `ciphertext_hash` references the
    /// staged blob, self-verify through [`verify_asset_hashed`], register the asset in the library
    /// (chain, sidecar, sealed metadata blob, plaintext, derivatives, index row — the same
    /// writes `commit_signed_create` makes for an import), and only then drop the inbox row. A
    /// registration failure leaves the drop in the inbox, and no plaintext in the library.
    ///
    /// The drop is never held whole, whatever its size, but for a still the decoder takes, which
    /// is held as an import holds it. Returns the [`AdoptedDrop`]: the
    /// signed manifest plus the metadata blob and provenance record a push publishes. SSoT:
    /// [Web Upload] — Review and adopt-in-place.
    ///
    /// [Web Upload]: https://docs/design/web-upload/
    #[tracing::instrument(skip_all, fields(drop_id = %drop.0, album_id = %album_id))]
    fn adopt(
        &mut self,
        drop: DropId,
        album_id: Uuid,
    ) -> std::result::Result<AdoptedDrop, DropError> {
        let entry = self.inbox.get(&drop).ok_or(DropError::NotFound)?;
        let descriptor = entry.descriptor.clone();
        let via_link = entry.via_link;

        // Decapsulate the guest-chosen K and the file's name with the link's Drop Key.
        let drop_key = self.drop_keypair(&via_link)?;
        let OpenedDropKey { file_key, filename } = open_drop_key(&drop_key, via_link, &descriptor)?;

        let album = self
            .album(&album_id)
            .map_err(|_| DropError::LinkRefused("destination album not found"))?;
        let epoch = album.current_epoch;
        let amk = Amk::from_bytes(album.amks[&epoch]);
        let file_id = Uuid::now_v7();

        let ext = adopted_extension(filename.as_deref());
        let capture_timestamp = now_rfc3339();
        let capture_utc = capture_timestamp
            .parse::<jiff::Timestamp>()
            .map_or(0, jiff::Timestamp::as_second);

        // The adopter can decrypt the staged bytes (it now holds K) to author the sidecar's
        // plaintext hash and preview; the bulk ciphertext itself never moves.
        let OpenedDrop {
            canonical,
            plaintext_hash,
            still,
            original,
        } = self.open_staged_drop(drop, entry, &file_key, (capture_utc, file_id, &ext))?;

        // The import's still pipeline over the decrypted plaintext, before the sidecar is
        // signed: header-derived `content_type`, pixel `dimensions`, the chromahash `lqip`, and
        // signed thumbnail derivatives to persist once the asset's own files are durable. Each
        // derivative is sealed under its own AMK-derived key and fresh nonce prefix — the
        // guest's `K` covers the original only — and the `original` sentinel references the
        // staged blob through `canonical`, which is that blob's address and prefix. Never fatal
        // over pixels: an undecodable drop adopts with the reason in `status`. A drop has no
        // path and no EXIF yet, so the source is labelled by drop id for logs and carries an
        // empty extract (dimensions then come from decoded pixels or not at all).
        let source_label = std::path::PathBuf::from(format!("drop:{}", drop.0));
        let source = StillSource {
            plaintext: &still,
            size: canonical.plaintext_size,
            ext: &ext,
            src: &source_label,
            exif: &ExifExtract::default(),
        };
        let decoded = match StillFormat::detect(&still, &ext) {
            // A guest chose these bytes, so no decoder outside this program reads them.
            Some(format) if format.needs_platform_decoder() => {
                DecodedStill::left_undecoded(&source, format)
            }
            _ => decode_still(&source),
        };
        let PreparedStill {
            format,
            dimensions,
            lqip,
            derivatives,
            deferred_formats,
            status: derivative_status,
            preview_to_make: _,
        } = self
            .prepare_still(decoded, file_id, album_id, capture_utc, &amk, &canonical)
            .map_err(|e| {
                tracing::error!(
                    asset_id = %file_id,
                    drop_id = %drop.0,
                    error = %e,
                    "adoption: the workspace could not author signed derivatives; the drop stays \
                     in the inbox"
                );
                DropError::Register(format!("derivatives: {e}"))
            })?;
        std::mem::drop(still);
        tracing::debug!(
            asset_id = %file_id,
            drop_id = %drop.0,
            status = ?derivative_status,
            derivatives = derivatives.len(),
            deferred_formats,
            "adoption: still pipeline ran over the drop's plaintext"
        );

        // Author + sign the sidecar. `created_by`/author is the adopter: the guest is never a
        // signer.
        let mut sidecar = SidecarV1 {
            sidecar_schema: SIDECAR_SCHEMA_V1,
            crypto_suite_id: CRYPTO_SUITE_ID,
            uuid: file_id,
            hash: plaintext_hash,
            capture_timestamp,
            capture_tz: None,
            capture_timestamp_user: Lww::new(),
            import_timestamp: now_rfc3339(),
            // Header-derived wherever the bytes name a still Capsule models; the guest's
            // self-asserted type is the fallback for everything else (a video, say).
            content_type: format
                .map_or_else(|| descriptor.content_type.clone(), |f| f.mime().to_string()),
            dimensions,
            lqip,
            tags_user: Default::default(),
            tags_ai: Default::default(),
            caption: Default::default(),
            rating: Default::default(),
            stack_membership: Lww::new(),
            attached_to: Lww::new(),
            regions: Default::default(),
            cull: Lww::new(),
            hidden: Lww::new(),
            copied_from: None,
            camera_id: None,
            capture_settings: None,
            media_subtype: None,
            original_filename: filename.as_deref().and_then(clean_file_name),
            source_times: None,
            device_id: self.account.device.device_id,
            session_id: Uuid::now_v7(),
            gps: None,
            gps_capture: None,
            gps_user: Lww::new(),
            provenance_chain_hash: None,
            signed_by_user: None,
            signed_by_device: None,
            unknown: BTreeMap::new(),
            signature: None,
        };
        sidecar
            .sign(self.author(), self.device_signer.as_ref())
            .map_err(|_| DropError::Crypto("adopted sidecar signing failed"))?;

        // Seal the sidecar into the metadata blob (fresh nonce folded into the blob key; the
        // adoption is a create, so the id has no history).
        let (metadata_blob, blob_key) = seal_metadata_blob(
            &amk,
            &file_id,
            &sidecar.to_canonical_vec(),
            &mut Spent::new(AmkVersion(epoch)),
        )
        .map_err(|_| DropError::Crypto("adopted metadata blob seal failed"))?;
        let metadata_blob_hash = blob_ciphertext_hash(&metadata_blob);

        // Rewrap K under the album AMK (`asset-keywrap/v1`) — K is *carried* wrapped, not
        // derived, because an external party chose it.
        let wrapped_file_key = seal_file_key(&amk, &file_id, &file_key);

        let core = ManifestCore {
            version: ASSET_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            file_id,
            album_id,
            amk_version: AmkVersion(epoch),
            ciphertext_hash: descriptor.ciphertext_hash,
            plaintext_size: descriptor.plaintext_size,
            chunk_size: descriptor.chunk_size,
            nonce_prefix: descriptor.nonce_prefix,
            key_commitment: canonical.key_commitment,
            chunk_root: canonical.chunk_root,
            key_mode: KeyMode::Wrapped,
            wrapped_file_key: Some(WrappedFileKey(wrapped_file_key)),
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
        let manifest = core
            .sign(
                self.device_signer.as_ref(),
                album
                    .write_tier_signer()
                    .map_err(|_| DropError::Crypto("album holds no write capability"))?,
            )
            .map_err(|_| DropError::Crypto("adopting manifest signing failed"))?;

        // Self-verify through the one chokepoint against the address of the staged ciphertext, and
        // confirm the sealed metadata blob binds to the signed sidecar, before committing.
        let authority = self
            .authority(&album_id)
            .map_err(|_| DropError::Crypto("album has no attested authority"))?;
        let outcome = verify_asset_hashed(
            &manifest,
            &canonical.ciphertext_hash,
            &self.directory,
            authority,
            None,
        );
        if outcome != VerifyOutcome::Accept {
            return Err(DropError::Crypto(
                "adopting manifest failed self-verification",
            ));
        }
        if verify_metadata_binding(
            &manifest,
            &metadata_blob,
            &blob_key,
            &sidecar.to_canonical_vec(),
        ) != MetadataBinding::Bound
        {
            return Err(DropError::Crypto(
                "adopted metadata blob failed its binding",
            ));
        }

        // Register the asset exactly as `commit_signed_create` does for an import: a
        // one-record chain headed by the adopting `create`, the sealed metadata blob kept
        // beside it (it cannot be regenerated), the plaintext at the asset's media path (the
        // library holds plaintext; the wrapped key regenerates the guest's ciphertext from it),
        // and the queryable index row.
        let record = ProvenanceRecord::new(file_id, manifest.clone(), None);
        let mut chain = ProvenanceChain::new();
        chain
            .append(record.clone())
            .map_err(|e| DropError::Register(format!("chain: {e}")))?;
        let asset = AssetState {
            asset_id: file_id,
            album_id,
            ext,
            capture_utc,
            chain,
            sidecar,
            metadata_blob: metadata_blob.clone(),
            stack: None,
        };
        let register = |ws: &Self| -> super::Result<()> {
            ws.write_staged_asset(&asset, Some(original))?;
            // After the asset's own files, as on import: a derivative is regenerable, so a
            // failure to write one is logged and never fails the adoption.
            ws.persist_derivatives(&asset, &derivatives);
            ws.index_asset_with_original(
                &asset,
                usize::try_from(canonical.plaintext_size).unwrap_or(usize::MAX),
                OriginalOwner::Device,
            )
        };
        if let Err(e) = register(self) {
            tracing::error!(
                asset_id = %file_id,
                drop_id = %drop.0,
                error = %e,
                "adoption verified but the asset could not be registered; the drop stays in the inbox"
            );
            return Err(DropError::Register(e.to_string()));
        }
        self.assets.insert(file_id, asset);

        // The drop is now a library asset — remove the inbox row (atomic on the server side).
        self.inbox.remove(&drop);
        tracing::info!(
            asset_id = %file_id,
            drop_id = %drop.0,
            album_id = %album_id,
            derivatives = ?derivative_status,
            "adopted a guest drop into the library"
        );
        Ok(AdoptedDrop {
            manifest,
            metadata_blob,
            record,
            derivatives: derivative_status,
            deferred_formats: deferred_formats as u32,
        })
    }

    /// Discard a pending drop the owner rejects; its bytes are GC'd and the quota freed.
    fn discard(&mut self, drop: DropId) -> std::result::Result<(), DropError> {
        self.inbox.remove(&drop).ok_or(DropError::NotFound)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
