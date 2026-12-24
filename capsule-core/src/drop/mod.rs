//! Web-upload guest drops (SSoT: [Web Upload]).
//!
//! A guest with an upload link seals each asset under a fresh random key `K`,
//! encapsulates `K` to the link's Drop Key, and uploads the sealed bytes to the
//! provisioning user's staging inbox. Nothing becomes a library asset until one of that
//! user's trusted clients **adopts** the drop — decapsulating `K`, rewrapping it under the
//! album AMK (`asset-keywrap/v1`, [`KeyMode::Wrapped`]), and signing an ordinary `create`
//! manifest. The guest is never a signer; drops never flow through `verify_asset`.
//!
//! This module owns the client-side halves: link issuance, drop sealing (compiled to WASM
//! for `capsule-web`), and adoption. The server halves (drop store, inbox, atomic
//! inbox→album promotion) live in the server's drop module.
//!
//! [Web Upload]: https://docs/design/web-upload/
//! [`KeyMode::Wrapped`]: crate::crypto::provenance::KeyMode

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::cbor;
use crate::crypto::encryption::{
    KEY_ENVELOPE_OVERHEAD, NONCE_PREFIX_LEN, StreamId, open_key_envelope,
    seal_key_envelope_with_nonce, seal_stream,
};
use crate::crypto::hash::{self, Hash32};
use crate::crypto::keys::{
    DEK_CIPHERTEXT_LEN, DEK_PUBLIC_LEN, DekKeypair, ESEED_LEN, SealedSecret,
    encapsulate_to_public_derand,
};
use crate::crypto::label::Label;
use crate::crypto::primitives::{Argon2Params, CRYPTO_SUITE_ID};
use crate::crypto::provenance::{AssetManifest, ProvenanceRecord};
use crate::crypto::{kdf, pwkdf, rng};

mod proof;

pub use proof::{PROOF_MAC_LEN, PROOF_NONCE_LEN, PassphraseProof};

/// Length of an upload-link opaque URL-path id: a **full 128 bits** of CSPRNG entropy —
/// never a structured/UUIDv7 id (identical rule to a [share link], whose embedded v7
/// timestamp would cut real entropy to ~62 bits). SSoT: [Web Upload] Security Contract.
///
/// [share link]: https://docs/design/share-links/#security-contract
/// [Web Upload]: https://docs/design/web-upload/
pub const OPAQUE_ID_LEN: usize = 16;

/// Draw a fresh opaque upload-link URL-path id: a full 128 bits of CSPRNG entropy, **not** a
/// structured or sequential identifier. Mirrors the share-link opaque-id discipline exactly
/// (SSoT: [Web Upload] Security Contract — the URL is `.../u/{opaque-id}#{drop_pubkey}`).
///
/// [Web Upload]: https://docs/design/web-upload/
pub fn generate_opaque_id() -> [u8; OPAQUE_ID_LEN] {
    rng::random_array::<OPAQUE_ID_LEN>()
}

/// Length of the salt an upload link's passphrase verifier is derived with.
pub const PASSPHRASE_SALT_LEN: usize = 32;

/// The longest file name a drop carries, in bytes of UTF-8. A longer one is cut by
/// [`fit_filename`].
pub const MAX_FILENAME_LEN: usize = 255;

/// What the drop's key envelope seals: `K`, the name's length, and the name in a field of one size.
const SEALED_PART_LEN: usize = 32 + 1 + MAX_FILENAME_LEN;

/// Length of every drop's `kem_ct`: the KEM ciphertext, then the envelope around the key and the
/// name. One length for all, so it tells the server nothing about the name, and the server refuses
/// any other.
pub const DROP_KEM_CT_LEN: usize = DEK_CIPHERTEXT_LEN + KEY_ENVELOPE_OVERHEAD + SEALED_PART_LEN;

/// A provisioned upload link: the server-held record plus the fragment-delivered public
/// half. The `opaque_id` follows the share-link rule (random ≥128-bit, never structured);
/// `drop_pubkey` travels only in the URL fragment and never reaches the server.
#[derive(Debug, Clone)]
pub struct UploadLink {
    /// The link's random 128-bit opaque id: the URL path component, and what the owner's devices
    /// and the server both know the link by.
    pub link_id: UploadLinkId,
    /// The Drop Key public half (KEM encapsulation key; URL fragment only).
    pub drop_pubkey: Vec<u8>,
    /// The Drop Key's private half, sealed for the owner. The server keeps it, so any device of
    /// the owner's can open what arrives.
    pub sealed_drop_key: SealedSecret,
    /// The caps this link was provisioned with.
    pub caps: LinkCaps,
    /// The passphrase gate, if the link has one.
    pub passphrase: Option<PassphraseVerifier>,
}

impl UploadLink {
    /// The URL fragment a guest needs: the Drop Key's public half, and for a link with a
    /// passphrase what the verifier is derived with.
    ///
    /// ```text
    /// <base64url(drop_pubkey)>[~<mem_kib>~<t_cost>~<p_cost>~<hex(salt)>]
    /// ```
    #[must_use]
    pub fn fragment(&self) -> String {
        use base64::Engine as _;
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&self.drop_pubkey);
        match &self.passphrase {
            None => key,
            Some(gate) => format!(
                "{key}~{}~{}~{}~{}",
                gate.mem_kib,
                gate.t_cost,
                gate.p_cost,
                hex::encode(gate.salt)
            ),
        }
    }
}

/// What a guest reads out of an upload link's fragment: the reverse of [`UploadLink::fragment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestFragment {
    /// The Drop Key's public half.
    pub drop_pubkey: Vec<u8>,
    /// For a link with a passphrase, the salt and the cost its verifier is derived with.
    pub passphrase: Option<([u8; PASSPHRASE_SALT_LEN], Argon2Params)>,
}

impl GuestFragment {
    /// Read `text`, the fragment without its `#`. `None` when it is not whole.
    ///
    /// The cost comes from whoever wrote the link, so one no shipped preset reaches is refused: it
    /// would take a sender's memory for as long as it liked.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        use base64::Engine as _;
        let mut fields = text.split('~');
        let drop_pubkey = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(fields.next()?)
            .ok()
            .filter(|key| key.len() == DEK_PUBLIC_LEN)?;
        let gate: Vec<&str> = fields.collect();
        let passphrase = match gate.as_slice() {
            [] => None,
            [mem_kib, t_cost, p_cost, salt] => {
                let cost =
                    |field: &str, most: u32| field.parse().ok().filter(|n| (1..=most).contains(n));
                let params = Argon2Params {
                    mem_kib: cost(mem_kib, MAX_GUEST_MEM_KIB)?,
                    t_cost: cost(t_cost, MAX_GUEST_PASSES)?,
                    p_cost: cost(p_cost, MAX_GUEST_PASSES)?,
                };
                let mut bytes = [0; PASSPHRASE_SALT_LEN];
                hex::decode_to_slice(salt, &mut bytes).ok()?;
                Some((bytes, params))
            }
            _ => return None,
        };
        Some(Self {
            drop_pubkey,
            passphrase,
        })
    }
}

/// The most memory a link may ask a sender's key derivation for: 1 GiB.
const MAX_GUEST_MEM_KIB: u32 = 1024 * 1024;

/// The most passes, and the most lanes, a link may ask for.
const MAX_GUEST_PASSES: u32 = 16;

/// Identifies a provisioned upload link: its opaque id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UploadLinkId(pub [u8; OPAQUE_ID_LEN]);

impl UploadLinkId {
    /// The id as it travels in a URL: lowercase hex.
    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    /// Read an id from its URL form. `None` when it is not 32 lowercase hex digits.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        let mut id = [0; OPAQUE_ID_LEN];
        hex::decode_to_slice(text, &mut id).ok()?;
        (hex::encode(id) == text).then_some(Self(id))
    }
}

/// Identifies a pending drop in the provisioning user's inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DropId(pub Uuid);

/// Per-link caps, enforced server-side at the no-key layer on every drop-session
/// creation ([Web Upload — Security Contract](https://docs/design/web-upload/)).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkCaps {
    /// RFC 3339 expiry; `None` = no expiry (revocation still applies).
    pub expires_at: Option<String>,
    /// Cumulative byte cap across all drops on this link.
    pub max_total_bytes: Option<u64>,
    /// Maximum number of files this link may deposit.
    pub max_file_count: Option<u32>,
    /// Maximum single-file size.
    pub max_file_size: Option<u64>,
    /// Whether the link dies after its first successful drop.
    pub single_use: bool,
}

/// The unsigned descriptor a guest uploads beside the sealed ciphertext. Deliberately
/// **not** an `AssetManifest`: no signatures, no `album_id`, no provenance link. Its
/// integrity is established only when a trusted client opens `kem_ct`, whose key is derived from
/// every other field and the link, and the STREAM tags verify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropDescriptor {
    /// Closed enum for the link's pinned `protocol_version` (same set as a manifest's).
    pub content_type: String,
    /// Total plaintext byte length.
    pub plaintext_size: u64,
    /// The STREAM plaintext chunk size (owned by Encryption).
    pub chunk_size: u32,
    /// The STREAM nonce prefix used for this seal.
    pub nonce_prefix: [u8; 7],
    /// Content-address digest of the STREAM ciphertext.
    pub ciphertext_hash: Hash32,
    /// `K` and the file's name, encapsulated to the link's Drop Key: always
    /// [`DROP_KEM_CT_LEN`] bytes.
    #[serde(with = "serde_bytes")]
    pub kem_ct: Vec<u8>,
}

/// What the wrap of a drop's key is derived from besides the KEM secret: the link, and every field
/// of the descriptor but the wrap itself. Hashed as canonical CBOR.
#[derive(Serialize)]
struct WrapContext<'a> {
    opaque_id: [u8; OPAQUE_ID_LEN],
    crypto_suite_id: u16,
    content_type: &'a str,
    plaintext_size: u64,
    chunk_size: u32,
    nonce_prefix: [u8; NONCE_PREFIX_LEN],
    ciphertext_hash: Hash32,
}

impl DropDescriptor {
    /// The key that wraps this drop's `K`, from the KEM's shared secret:
    /// `HKDF(shared_secret, salt = SHA-256(CBOR(link, descriptor)), info = drop-key-wrap/v1)`.
    ///
    /// A server that changes a field, or files the drop under another link, leaves a wrap that
    /// does not open.
    fn wrap_key(&self, link: UploadLinkId, shared_secret: &[u8; 32]) -> Zeroizing<[u8; 32]> {
        let context = cbor::to_canonical_vec(&WrapContext {
            opaque_id: link.0,
            crypto_suite_id: CRYPTO_SUITE_ID,
            content_type: &self.content_type,
            plaintext_size: self.plaintext_size,
            chunk_size: self.chunk_size,
            nonce_prefix: self.nonce_prefix,
            ciphertext_hash: self.ciphertext_hash,
        })
        .expect("a record of strings and integers encodes");
        let salt = hash::hash_bytes(&context);
        Zeroizing::new(kdf::derive_key32(
            shared_secret,
            salt.as_bytes(),
            Label::DropKeyWrap,
        ))
    }
}

/// What a drop's `kem_ct` holds, opened by the owner.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenedDropKey {
    /// `K`, the key the guest chose.
    pub file_key: Zeroizing<[u8; 32]>,
    /// The file's name on the guest's device, if it had one. The guest's own claim: whoever shows
    /// it treats it as untrusted text.
    pub filename: Option<String>,
}

impl std::fmt::Debug for OpenedDropKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Neither the key nor the name belongs in a log.
        f.write_str("OpenedDropKey(****)")
    }
}

impl DropDescriptor {
    /// Which sealing the drop's blob is. The guest chose the key, so it has no epoch.
    #[must_use]
    pub fn stream_id(&self) -> StreamId {
        StreamId::without_epoch(self.nonce_prefix)
    }
}

/// A sealed drop ready for upload: the descriptor plus the STREAM ciphertext.
#[derive(Debug, Clone)]
pub struct SealedDrop {
    /// The unsigned descriptor.
    pub descriptor: DropDescriptor,
    /// The STREAM ciphertext bytes.
    pub ciphertext: Vec<u8>,
}

/// A drop awaiting review in the provisioning user's inbox.
#[derive(Debug, Clone)]
pub struct PendingDrop {
    /// The inbox row id.
    pub drop_id: DropId,
    /// The guest's descriptor.
    pub descriptor: DropDescriptor,
    /// The file's name on the guest's device, where the owner could open the drop's key and the
    /// guest gave one. Untrusted text.
    pub filename: Option<String>,
    /// The link it arrived through.
    pub via_link: UploadLinkId,
    /// Server-attested arrival time (RFC 3339, `received_at`).
    pub received_at: String,
}

/// What adopting a drop produced: the asset it became, and the index tier a push publishes.
///
/// The drop's ciphertext is not here — the server already holds it as the inbox blob the
/// manifest's `ciphertext_hash` names, and adoption promotes it in place. What the server does
/// not hold until the owner uploads it is the **index tier**: the provenance record (the
/// asset's chain head) and the sealed metadata blob. Both are un-regenerable — the blob's nonce
/// is folded into its key — so they are handed back rather than left for a caller to rebuild.
#[derive(Debug, Clone)]
pub struct AdoptedDrop {
    /// The signed adopting `create` manifest (`key_mode = wrapped`). Its `file_id` is the new
    /// asset's id.
    pub manifest: AssetManifest,
    /// The **exact** sealed metadata-blob wire bytes `manifest.core.metadata_blob_hash` commits
    /// to.
    pub metadata_blob: Vec<u8>,
    /// The asset's one provenance record — the `create` that heads its chain.
    pub record: ProvenanceRecord,
    /// Whether the import still pipeline produced thumbnail derivatives, dimensions and an
    /// LQIP for the adopted bytes, and if not, why — the same report an import returns.
    /// Adoption never fails over unreadable pixels, so this is a report, not a rejection.
    ///
    /// Native-only: the pipeline lives in `lifecycle`, which the WASM sealing build omits,
    /// and only a native client adopts.
    #[cfg(feature = "native")]
    pub derivatives: crate::derivative_format::DerivativeStatus,
    /// How many `(tier, format)` pairs the tier table commits to and this build cannot
    /// encode; zero when the still did not decode, because nothing was attempted.
    #[cfg(feature = "native")]
    pub deferred_formats: u32,
}

impl AdoptedDrop {
    /// The adopted asset's id (the manifest's `file_id`).
    #[must_use]
    pub fn asset_id(&self) -> Uuid {
        self.manifest.core.file_id
    }
}

/// Failure surfaced by the drop lifecycle.
#[derive(Debug, Error)]
pub enum DropError {
    /// The link is expired, revoked, or over a cap.
    #[error("upload link refused: {0}")]
    LinkRefused(&'static str),
    /// The KEM decapsulation or STREAM verification failed.
    #[error("drop crypto failure: {0}")]
    Crypto(&'static str),
    /// The drop was not found in the caller's inbox.
    #[error("pending drop not found")]
    NotFound,
    /// The verified adoption could not be written into the library (its files or its index
    /// row). The drop stays in the inbox, so the adoption can be retried.
    #[error("adopted drop could not be registered: {0}")]
    Register(String),
}

/// An Argon2id **abuse-gate** verifier for a passphrase-protected upload link. Unlike a
/// [share-link passphrase] (which wraps a *read* secret the client unwraps locally), this
/// gates a **write**, so the server must verify possession: the link record stores the
/// `verifier`, and the guest proves possession at drop-session creation with a
/// [`PassphraseProof`]. The salt and the parameters travel in the link's fragment, because the
/// guest needs them and the server does not. The passphrase and the derived value are never
/// transmitted by the guest, and this adds **no**
/// confidentiality — the guest already encrypts every asset (SSoT: [Web Upload] Security
/// Contract — Optional passphrase).
///
/// [share-link passphrase]: https://docs/design/share-links/#security-contract
/// [Web Upload]: https://docs/design/web-upload/
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassphraseVerifier {
    /// Argon2id memory cost (KiB) used to derive the verifier.
    pub mem_kib: u32,
    /// Argon2id iteration cost `t`.
    pub t_cost: u32,
    /// Argon2id parallelism `p`.
    pub p_cost: u32,
    /// CSPRNG salt.
    pub salt: [u8; PASSPHRASE_SALT_LEN],
    /// The Argon2id output a guest's proof is keyed by.
    pub verifier: [u8; 32],
}

impl PassphraseVerifier {
    /// Derive a fresh verifier for `passphrase` under `params` (a fresh random salt each
    /// time). The KDF cost rate-limits guessing on top of the serve path's per-IP/per-link
    /// limiters.
    pub fn derive(passphrase: &str, params: Argon2Params) -> Result<Self, DropError> {
        Self::with_salt(passphrase, rng::random_array(), params)
    }

    /// The verifier a guest derives again, from the passphrase it typed and what the link's
    /// fragment carries. Deriving is slow on purpose: do it once for a batch of files.
    ///
    /// # Errors
    ///
    /// [`DropError::Crypto`] when the parameters are ones Argon2id does not take.
    pub fn with_salt(
        passphrase: &str,
        salt: [u8; PASSPHRASE_SALT_LEN],
        params: Argon2Params,
    ) -> Result<Self, DropError> {
        let verifier = pwkdf::derive_wrap_key(passphrase.as_bytes(), &salt, params)
            .map_err(|_| DropError::Crypto("passphrase verifier derivation failed"))?;
        Ok(Self {
            mem_kib: params.mem_kib,
            t_cost: params.t_cost,
            p_cost: params.p_cost,
            salt,
            verifier: *verifier,
        })
    }

    /// A fresh proof for one file through `link`, made at `sent_at`, in seconds since the Unix
    /// epoch.
    #[must_use]
    pub fn prove(&self, link: UploadLinkId, sent_at: u64) -> PassphraseProof {
        PassphraseProof::new(&self.verifier, &link.0, sent_at)
    }
}

/// Issues and revokes upload links on a trusted (native) client — the seam
/// `capsule-library`'s `Workspace` implements. Provisioning mints the Drop Key, seals its
/// private half under the master key for this link, and registers the link record.
pub trait UploadLinkIssuer {
    /// Provision an upload link with `caps`; `passphrase` adds the server-verified
    /// Argon2id abuse gate (never transmitted — the record stores a verifier).
    fn create_link(
        &mut self,
        caps: LinkCaps,
        passphrase: Option<&str>,
    ) -> Result<UploadLink, DropError>;

    /// Revoke a link; the serve path refuses it within its fail-closed cache window.
    fn revoke_link(&mut self, link: UploadLinkId) -> Result<(), DropError>;
}

/// Reviews and adopts pending drops on a trusted (native) client — decapsulate `K`,
/// rewrap under the destination album's AMK, author the sidecar, sign the `create`
/// manifest with `key_mode = wrapped`, and submit the atomic inbox→album promotion.
pub trait DropAdopter {
    /// The provisioning user's pending drops.
    fn list_inbox(&self) -> Result<Vec<PendingDrop>, DropError>;

    /// Adopt a drop into `album_id` in place (no byte re-upload). The drop becomes a
    /// library asset — registered with its one-record provenance chain and sealed metadata
    /// blob, exactly as an import registers one, including the import's still pipeline
    /// (header-derived `content_type`, pixel dimensions, LQIP, signed thumbnail derivatives)
    /// — and the returned [`AdoptedDrop`] carries what publishing it needs: the signed
    /// adopting `create` manifest (whose `ciphertext_hash` references the inbox blob), the
    /// sealed metadata blob, and the provenance record.
    fn adopt(&mut self, drop: DropId, album_id: Uuid) -> Result<AdoptedDrop, DropError>;

    /// Discard a pending drop; its bytes are GC'd and the quota freed.
    fn discard(&mut self, drop: DropId) -> Result<(), DropError>;
}

/// `name` as a drop carries it: whole when it fits [`MAX_FILENAME_LEN`], else its beginning with
/// its extension kept, cut between characters. `None` for an empty name.
#[must_use]
pub fn fit_filename(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    if name.len() <= MAX_FILENAME_LEN {
        return Some(name.to_owned());
    }
    // An extension longer than this is no extension, and is cut with the rest.
    const LONGEST_EXTENSION: usize = 16;
    let extension = name
        .rfind('.')
        .map(|dot| &name[dot..])
        .filter(|extension| extension.len() <= LONGEST_EXTENSION)
        .unwrap_or("");
    let stem = &name[..name.floor_char_boundary(MAX_FILENAME_LEN - extension.len())];
    Some([stem, extension].concat())
}

/// Seal `plaintext` for a guest drop through `link`: draw a fresh random `K`, STREAM-encrypt under
/// it, and encapsulate `K` and the file's name to `drop_pubkey` (the link's KEM public half, from
/// the URL fragment). Runs in the browser (WASM) and on native clients alike — it is the **only**
/// path compiled to `wasm32-unknown-unknown`.
///
/// The `kem_ct` is a KEM-DEM: the X-Wing ciphertext, encapsulating a fresh shared secret to the
/// Drop Key, followed by a [key envelope](crate::crypto::encryption::seal_key_envelope) around `K`
/// and the name. The envelope's key is derived from the shared secret, the link and every other
/// field of the descriptor, so the server can alter none of them. `K` was chosen by the guest and
/// is **carried** wrapped — it is never derived from an AMK — so a weak or reused `K` compromises
/// at most its own drop (SSoT: [Web Upload] Failure Modes).
///
/// # Errors
///
/// [`DropError::Crypto`] when `drop_pubkey` is not a Drop Key.
///
/// [Web Upload]: https://docs/design/web-upload/
pub fn seal_drop(
    plaintext: &[u8],
    drop_pubkey: &[u8],
    link: UploadLinkId,
    content_type: &str,
    filename: Option<&str>,
) -> Result<SealedDrop, DropError> {
    let mut ciphertext = Vec::new();
    let descriptor = seal_drop_from(
        plaintext,
        &mut ciphertext,
        drop_pubkey,
        link,
        content_type,
        filename,
    )?;
    Ok(SealedDrop {
        descriptor,
        ciphertext,
    })
}

/// [`seal_drop`] over a file that is read and written in pieces, for a sender that does not hold it
/// whole. Returns the descriptor of what it wrote to `ciphertext`.
///
/// # Errors
///
/// As [`seal_drop`], and [`DropError::Crypto`] when the file cannot be read or written.
pub fn seal_drop_from(
    plaintext: impl std::io::Read,
    ciphertext: impl std::io::Write,
    drop_pubkey: &[u8],
    link: UploadLinkId,
    content_type: &str,
    filename: Option<&str>,
) -> Result<DropDescriptor, DropError> {
    // Every value the seal randomizes comes from the OS CSPRNG here, and nowhere else in a shipping
    // build can a caller supply one.
    seal_drop_with(
        plaintext,
        ciphertext,
        drop_pubkey,
        link,
        content_type,
        filename,
        &DropRandomness {
            k: rng::random_array(),
            nonce_prefix: rng::random_array(),
            eseed: rng::random_array(),
            envelope_nonce: rng::random_array(),
        },
    )
}

/// Every value [`seal_drop`] draws at random.
pub struct DropRandomness {
    /// The asset key `K`.
    pub k: [u8; 32],
    /// The STREAM nonce prefix.
    pub nonce_prefix: [u8; NONCE_PREFIX_LEN],
    /// The X-Wing encapsulation seed (`m ‖ x25519-ephemeral`).
    pub eseed: [u8; ESEED_LEN],
    /// The nonce of the envelope around `K` and the name.
    pub envelope_nonce: [u8; 12],
}

/// [`seal_drop`] with every randomized value supplied, so the browser's seal can be compared byte
/// for byte with this one, and a fixture is a function of its inputs. Reusing a
/// `(k, nonce_prefix)` pair breaks both files, so no shipping build has this.
///
/// # Errors
///
/// As [`seal_drop`].
#[cfg(any(test, feature = "test-support"))]
pub fn seal_drop_derand(
    plaintext: &[u8],
    drop_pubkey: &[u8],
    link: UploadLinkId,
    content_type: &str,
    filename: Option<&str>,
    randomness: &DropRandomness,
) -> Result<SealedDrop, DropError> {
    let mut ciphertext = Vec::new();
    let descriptor = seal_drop_with(
        plaintext,
        &mut ciphertext,
        drop_pubkey,
        link,
        content_type,
        filename,
        randomness,
    )?;
    Ok(SealedDrop {
        descriptor,
        ciphertext,
    })
}

fn seal_drop_with(
    plaintext: impl std::io::Read,
    ciphertext: impl std::io::Write,
    drop_pubkey: &[u8],
    link: UploadLinkId,
    content_type: &str,
    filename: Option<&str>,
    randomness: &DropRandomness,
) -> Result<DropDescriptor, DropError> {
    let id = StreamId::without_epoch(randomness.nonce_prefix);
    let (enc, _) = seal_stream(&randomness.k, id, plaintext, ciphertext)
        .map_err(|_| DropError::Crypto("the file could not be sealed"))?;
    let mut descriptor = DropDescriptor {
        content_type: content_type.to_owned(),
        plaintext_size: enc.plaintext_size,
        chunk_size: enc.chunk_size,
        nonce_prefix: enc.nonce_prefix,
        ciphertext_hash: enc.ciphertext_hash,
        kem_ct: Vec::new(),
    };

    write_drop_key(&mut descriptor, drop_pubkey, link, filename, randomness)?;
    Ok(descriptor)
}

/// The last step of [`seal_drop_derand`] on its own, over a descriptor a test altered.
///
/// # Errors
///
/// As [`seal_drop`].
#[cfg(any(test, feature = "test-support"))]
pub fn seal_drop_key(
    descriptor: &mut DropDescriptor,
    drop_pubkey: &[u8],
    link: UploadLinkId,
    filename: Option<&str>,
    randomness: &DropRandomness,
) -> Result<(), DropError> {
    write_drop_key(descriptor, drop_pubkey, link, filename, randomness)
}

/// Write a descriptor's `kem_ct`: encapsulate a shared secret to the Drop Key, and wrap `K` and
/// the name under a key derived from it, the link and the descriptor as it stands. The last step
/// of a seal, because it binds everything before it.
fn write_drop_key(
    descriptor: &mut DropDescriptor,
    drop_pubkey: &[u8],
    link: UploadLinkId,
    filename: Option<&str>,
    randomness: &DropRandomness,
) -> Result<(), DropError> {
    let (mut kem_ct, shared_secret) = encapsulate_to_public_derand(drop_pubkey, &randomness.eseed)
        .map_err(|_| DropError::Crypto("drop key encapsulation failed"))?;
    let shared_secret = Zeroizing::new(shared_secret);
    let filename = filename.and_then(fit_filename).unwrap_or_default();
    let mut part = Zeroizing::new([0_u8; SEALED_PART_LEN]);
    part[..32].copy_from_slice(&randomness.k);
    part[32] = u8::try_from(filename.len()).expect("fit_filename bounds the name");
    part[33..33 + filename.len()].copy_from_slice(filename.as_bytes());
    let envelope = seal_key_envelope_with_nonce(
        &descriptor.wrap_key(link, &shared_secret),
        randomness.envelope_nonce,
        part.as_slice(),
    );
    kem_ct.extend_from_slice(&envelope);
    descriptor.kem_ct = kem_ct;
    Ok(())
}

/// Recover the guest-chosen key `K` and the file's name from a drop that arrived through `link`,
/// with the Drop Key's private half — the first step of [adoption]. A `kem_ct` of another length,
/// a foreign or altered one, a descriptor of which any field was changed, another link and a wrong
/// Drop Key all fail closed ([`DropError::Crypto`]).
///
/// # Errors
///
/// [`DropError::Crypto`], as above.
///
/// [adoption]: https://docs/design/web-upload/#4-review-and-adopt-in-place-native-client-provisioning-user
pub fn open_drop_key(
    drop_key: &DekKeypair,
    link: UploadLinkId,
    descriptor: &DropDescriptor,
) -> Result<OpenedDropKey, DropError> {
    if descriptor.kem_ct.len() != DROP_KEM_CT_LEN {
        return Err(DropError::Crypto("kem_ct has the wrong length"));
    }
    let (ct, envelope) = descriptor.kem_ct.split_at(DEK_CIPHERTEXT_LEN);
    let shared_secret = drop_key
        .decapsulate(ct)
        .map(Zeroizing::new)
        .map_err(|_| DropError::Crypto("drop key decapsulation failed"))?;
    let part = open_key_envelope(&descriptor.wrap_key(link, &shared_secret), envelope)
        .map_err(|_| DropError::Crypto("wrapped drop key open failed"))?;

    let mut file_key = Zeroizing::new([0_u8; 32]);
    file_key.copy_from_slice(&part[..32]);
    let (name, padding) = part[33..].split_at(usize::from(part[32]));
    if padding.iter().any(|byte| *byte != 0) {
        return Err(DropError::Crypto("the sealed file name is malformed"));
    }
    let filename = std::str::from_utf8(name)
        .map_err(|_| DropError::Crypto("the sealed file name is malformed"))?;
    Ok(OpenedDropKey {
        file_key,
        filename: (!filename.is_empty()).then(|| filename.to_owned()),
    })
}

#[cfg(test)]
mod tests;
