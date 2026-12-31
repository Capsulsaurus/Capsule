//! Share links — link generation and capability validation (SSoT: [Share Links]).
//!
//! A share link grants **view-only** access to an asset or album to a recipient with no
//! Capsule account: `https://server.tld/s/{opaque-id}#{fragment}`. The fragment carries what opens
//! the link and never reaches the server; an optional passphrase wraps the keys a second time via
//! the password-based KDF, unwrapped **client-side** (the server stores and returns only the
//! wrapped material). The serving endpoints live in the server's share module; this module owns
//! link generation, the encapsulation crypto, and the recipient's side ([`ShareReader`]).
//!
//! ## Cryptographic shape
//!
//! Per link:
//!
//! 1. A fresh [`LinkKeys`]: a random **link secret** and a hybrid signing key that signs for this
//!    link and nothing else. The [`LinkFragment`] is the secret and the SHA-256 of the signing
//!    key's public half.
//! 2. The scope's [`ScopeMaterial`] (one file key per covered asset, never an album key) is
//!    serialized to canonical CBOR and sealed in a key envelope under
//!    `HKDF(link_secret, salt=opaque_id)`. The sealed bytes are opaque to the server.
//! 3. **If** a passphrase is supplied, that sealed blob is wrapped a **second** time under
//!    an [Argon2id][pw] key ([`crate::crypto::pwkdf`]) — the passphrase never leaves the
//!    client, and the server stores only this wrapped form (served from
//!    `/s/{opaque-id}/wrapped-secret`). See [`WrappedScope`].
//! 4. What the viewer needs besides the keys is a [`ShareMetadata`] record: each covered asset's
//!    content address and key-free parameters, and the sealed scope or the hash of the wrapped one.
//!    The link's key signs it, and it is sealed under another key derived from the link secret.
//!    [`publish_share`] builds it, and it is uploaded as the blob at the link's `metadata_hash`.
//!
//! A recipient opens the record with [`ShareReader::open`](crate::sharing::ShareReader::open), which refuses one the fragment's key
//! did not sign, and the keys with [`ShareReader::unlock`](crate::sharing::ShareReader::unlock). A link-only scope travels inside the
//! record; a passphrase scope is served only from `/s/{opaque-id}/wrapped-secret`, so the fragment
//! alone never opens what the passphrase guards.
//!
//! ## What the signature says
//!
//! That the record is the one the issuer published. Someone who has the link secret, which a
//! viewer does, can seal another record under it, and a server that got the address could serve
//! that one. It names no account and no device: a viewer learns nothing of who issued the link.
//!
//! [Share Links]: https://docs/design/share-links/
//! [pw]: https://docs/design/cryptography/primitives/#password-based-kdf

mod record;

use std::collections::BTreeMap;

pub use record::{
    OpenShare, SHARE_METADATA_VERSION, ScopeSource, ShareMetadata, SharePublication, ShareReader,
    SharedAsset, publish_share,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteArray;
use thiserror::Error;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::cbor;
use crate::crypto::encryption::{open_key_envelope, seal_key_envelope};
use crate::crypto::hash::{Hash32, hash_bytes};
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::label::Label;
use crate::crypto::primitives::Argon2Params;
use crate::crypto::pwkdf::{self, WrapPurpose, WrappedSecret};
use crate::crypto::{CryptoError, kdf, rng};

/// Length of the random link secret carried in the URL fragment. 32 bytes = 256 bits,
/// comfortably above the design's ≥128-bit floor for the link secret.
pub const LINK_SECRET_LEN: usize = 32;

/// Length of the opaque URL-path id: a **full 128 bits** of CSPRNG entropy — never a
/// structured/UUIDv7 id whose embedded timestamp would cut real entropy to ~62 bits
/// (SSoT: [Share Links] Security Contract — Opaque-id entropy).
///
/// [Share Links]: https://docs/design/share-links/
pub const OPAQUE_ID_LEN: usize = 16;

/// What a share link points at. The `{opaque-id}` itself carries **no** scope — the
/// server resolves scope from the link record, so the URL leaks nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareScope {
    /// A single asset.
    Asset(Uuid),
    /// A whole album.
    Album(Uuid),
}

/// Whether a link to an album covers the hidden photos of the album. A link to one asset covers that
/// asset either way, because its id names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HiddenAssets {
    /// The link covers none of them.
    #[default]
    LeftOut,
    /// The issuer asked for them, for this one link.
    Included,
}

/// Identifies an issued share link for revocation. Internal owner-held handle (never in
/// the URL), so a creation-time-leaking UUIDv7 is appropriate here — unlike the
/// URL-exposed [`ShareLink::opaque_id`], which must be non-structured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShareLinkId(pub Uuid);

/// The keys the issuing client makes for one link: the secret everything of the link is sealed
/// under, and the key that signs its record. Never sent to the server.
#[derive(Clone)]
pub struct LinkKeys {
    /// The random link secret.
    pub secret: [u8; LINK_SECRET_LEN],
    /// Signs this link's record, and nothing else ever.
    pub signing: HybridSigningKey,
}

impl LinkKeys {
    /// Draw a link's keys.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            secret: rng::random_array(),
            signing: HybridSigningKey::generate(),
        }
    }

    /// What the URL carries of them.
    #[must_use]
    pub fn fragment(&self) -> LinkFragment {
        LinkFragment {
            secret: self.secret,
            signer: hash_bytes(&self.signing.verifying_key().to_bytes()),
        }
    }
}

impl std::fmt::Debug for LinkKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkKeys(<redacted>)")
    }
}

/// What a share link's URL carries after the `#`.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkFragment {
    /// The random link secret.
    pub secret: [u8; LINK_SECRET_LEN],
    /// SHA-256 of the public key that signed the link's record.
    pub signer: Hash32,
}

impl LinkFragment {
    /// The fragment as a URL spells it: the secret, then the signer's hash, in lowercase hex.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.secret) + &self.signer.to_hex()
    }

    /// Read a fragment. `None` when it is not one: a link cut short in a message, or one issued
    /// before records were signed.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        let mut bytes = Zeroizing::new([0; LINK_SECRET_LEN + 32]);
        hex::decode_to_slice(text, bytes.as_mut_slice()).ok()?;
        let (secret, signer) = bytes.split_first_chunk()?;
        Some(Self {
            secret: *secret,
            signer: Hash32(signer.try_into().ok()?),
        })
    }
}

impl std::fmt::Debug for LinkFragment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkFragment(<redacted>)")
    }
}

/// What a link was issued over, as its viewer is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeKind {
    /// One asset.
    Asset,
    /// The assets an album held when the link was issued.
    Album,
}

/// The scope's decryption material — the keys that get encapsulated into the link: one file key
/// for each asset it covers, whatever that key came from. Never an album key, which would open
/// every other asset of its epoch, those added later included.
///
/// Serialized to canonical CBOR before sealing, so two implementations encapsulate
/// byte-identically.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeMaterial {
    /// What the link was issued over.
    pub kind: ScopeKind,
    /// Each covered asset's file key, by asset id.
    pub file_keys: BTreeMap<Uuid, ByteArray<32>>,
}

impl ScopeMaterial {
    /// The file key of `asset_id`.
    ///
    /// # Errors
    ///
    /// [`SharingError::ScopeUnavailable`] when the link does not cover it.
    pub fn file_key(&self, asset_id: &Uuid) -> Result<Zeroizing<[u8; 32]>, SharingError> {
        self.file_keys
            .get(asset_id)
            .map(|key| Zeroizing::new(**key))
            .ok_or(SharingError::ScopeUnavailable)
    }
}

impl std::fmt::Debug for ScopeMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopeMaterial")
            .field("kind", &self.kind)
            .field("assets", &self.file_keys.keys())
            .finish_non_exhaustive()
    }
}

impl Drop for ScopeMaterial {
    fn drop(&mut self) {
        for key in self.file_keys.values_mut() {
            key.zeroize();
        }
    }
}

/// The server-held, **opaque** encapsulation of a link's [`ScopeMaterial`]. The server
/// can neither open it nor observe the passphrase; it only stores and returns these bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WrappedScope {
    /// Encapsulated around the link secret only — opened with the fragment secret alone.
    LinkOnly {
        /// `seal_key_envelope(HKDF(link_secret, opaque_id), CBOR(scope_material))`.
        blob: Vec<u8>,
    },
    /// The link-secret encapsulation, **additionally** wrapped under an Argon2id
    /// passphrase key. Opened client-side (the passphrase never reaches the server); this
    /// is the material served from `/s/{opaque-id}/wrapped-secret`.
    Passphrase {
        /// `pwkdf::wrap(link_only_blob, passphrase)` — self-describing Argon2id params.
        wrapped: WrappedSecret,
    },
}

impl WrappedScope {
    /// Whether an Argon2id passphrase layer protects this material.
    pub fn is_passphrase_protected(&self) -> bool {
        matches!(self, WrappedScope::Passphrase { .. })
    }
}

/// A published revocation record. The serving endpoint refuses a link once its record
/// exists (within its fail-closed cache window — SSoT: [Share Links] Security Contract).
///
/// [Share Links]: https://docs/design/share-links/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationRecord {
    /// The revoked link.
    pub link_id: ShareLinkId,
    /// RFC 3339 revocation timestamp.
    pub revoked_at: String,
}

/// The issuer-held record for one live share link — the authoritative state the serving
/// endpoint consults: the opaque id it is addressed by, the scope it resolves to,
/// the server-held wrapped material, expiry, and any revocation record.
#[derive(Debug, Clone)]
pub struct ShareLinkRecord {
    /// Revocation handle.
    pub link_id: ShareLinkId,
    /// The random 128-bit opaque id (URL path component).
    pub opaque_id: [u8; OPAQUE_ID_LEN],
    /// What the link grants access to.
    pub scope: ShareScope,
    /// The opaque, server-held encapsulated scope material.
    pub wrapped_scope: WrappedScope,
    /// RFC 3339 expiry, if any.
    pub expires_at: Option<String>,
    /// RFC 3339 issuance timestamp.
    pub created_at: String,
    /// Present once the link has been revoked.
    pub revocation: Option<RevocationRecord>,
}

impl ShareLinkRecord {
    /// Whether the link is still live at `now`: not revoked and not past its expiry.
    /// The serving endpoint is fail-closed; this is the authoritative predicate it caches.
    pub fn is_live_at(&self, now: jiff::Timestamp) -> bool {
        if self.revocation.is_some() {
            return false;
        }
        match &self.expires_at {
            None => true,
            Some(ts) => ts.parse::<jiff::Timestamp>().is_ok_and(|exp| now < exp),
        }
    }
}

/// An issued share link: the server-held record fields plus the link's own keys, which **never**
/// leave the client except as the URL's fragment.
#[derive(Debug, Clone)]
pub struct ShareLink {
    /// Revocation handle.
    pub link_id: ShareLinkId,
    /// The random 128-bit opaque id (URL path component; never structured/UUIDv7).
    pub opaque_id: [u8; OPAQUE_ID_LEN],
    /// What the link grants access to.
    pub scope: ShareScope,
    /// Whether the hidden photos of the scope are covered. The server is not told.
    pub hidden: HiddenAssets,
    /// The link's secret and signing key. **Never** sent to the server; the server holds only
    /// [`wrapped_scope`](ShareLink::wrapped_scope) and what [`publish_share`] returns.
    pub keys: LinkKeys,
    /// The server-held, opaque encapsulation of the scope material.
    pub wrapped_scope: WrappedScope,
    /// RFC 3339 expiry, if any.
    pub expires_at: Option<String>,
}

impl ShareLink {
    /// Lowercase-hex of the opaque URL-path id.
    pub fn opaque_id_hex(&self) -> String {
        hex::encode(self.opaque_id)
    }

    /// The URL's fragment, without the `#`.
    pub fn fragment_hex(&self) -> String {
        self.keys.fragment().to_hex()
    }

    /// Whether the link is passphrase-protected (an Argon2id layer wraps the material).
    pub fn is_passphrase_protected(&self) -> bool {
        self.wrapped_scope.is_passphrase_protected()
    }
}

/// Failure surfaced by share-link issuance, revocation, and recipient-side opening.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SharingError {
    /// The scope does not exist or the issuer lacks access to it.
    #[error("share scope unavailable")]
    ScopeUnavailable,
    /// The link was not found (already revoked, or never issued).
    #[error("share link not found")]
    NotFound,
    /// The link is passphrase-protected but no passphrase was supplied to open it.
    #[error("share link is passphrase-protected but no passphrase was supplied")]
    PassphraseRequired,
    /// The supplied passphrase was wrong (or the wrapped secret was tampered with).
    #[error("wrong passphrase or corrupt wrapped secret")]
    WrongPassphrase,
    /// The wrapped secret declares a derivation cost outside the accepted bounds, so the
    /// passphrase was not tried.
    #[error("the share link's passphrase cost is out of bounds")]
    PassphraseCost,
    /// Key material could not be prepared or opened for the link secret.
    #[error("share crypto failure: {0}")]
    Crypto(&'static str),
    /// The record is not the one the link's issuer signed.
    #[error("the share record was not signed by the link's issuer")]
    NotAuthentic,
    /// A shared file is of a format, kind or suite newer than this build reads.
    #[error("the shared file needs a newer version of Capsule")]
    Unsupported,
    /// Material opened but is not a structure this reader understands (an unknown share
    /// metadata version, or a record that breaks one of its rules).
    #[error("malformed share material: {0}")]
    Malformed(&'static str),
    /// The sealed metadata record is over [`MAX_SHARE_RECORD_LEN`]: the link covers more than one
    /// record can describe.
    #[error("the share's record is {0} bytes; the limit is {MAX_SHARE_RECORD_LEN}")]
    TooLarge(usize),
}

/// The most a link's sealed metadata record may hold: 8 MiB. A record carries a few hundred bytes
/// per covered asset. A server refuses a longer one, so none is ever published.
pub const MAX_SHARE_RECORD_LEN: usize = 8 * 1024 * 1024;

/// Refuse a sealed record of `len` bytes that is over [`MAX_SHARE_RECORD_LEN`].
fn check_record_len(len: usize) -> Result<(), SharingError> {
    if len > MAX_SHARE_RECORD_LEN {
        return Err(SharingError::TooLarge(len));
    }
    Ok(())
}

/// Draw a fresh opaque URL-path id: a full 128 bits of CSPRNG entropy, **not** a
/// structured or sequential identifier (SSoT: [Share Links] Security Contract).
///
/// [Share Links]: https://docs/design/share-links/
pub fn generate_opaque_id() -> [u8; OPAQUE_ID_LEN] {
    rng::random_array::<OPAQUE_ID_LEN>()
}

/// Derive the link-secret wrapping key: `HKDF(ikm=link_secret, salt=opaque_id,
/// info=share-scope-wrap/v2)`. Salting with the opaque id binds the encapsulation to its
/// one link, so a wrapped blob only opens under the id it was issued for.
fn link_wrap_key(link_secret: &[u8; LINK_SECRET_LEN], opaque_id: &[u8; OPAQUE_ID_LEN]) -> [u8; 32] {
    kdf::derive_key32(link_secret, opaque_id, Label::ShareScopeWrap)
}

/// Encapsulate `material` around a fresh link secret, optionally adding the Argon2id
/// passphrase layer. Pure crypto — the caller supplies the CSPRNG-drawn secrets and the
/// resolved material, so it is unit-testable without a `Workspace`.
///
/// The issuer-side primitive [`open_scope`] reverses. Public so the cross-language KAT generator
/// (`cargo xtask share-kat`) can seal fixtures byte-identically to the native issuer, then have
/// the browser (`capsule-wasm`) reopen them.
pub fn encapsulate_scope(
    material: &ScopeMaterial,
    link_secret: &[u8; LINK_SECRET_LEN],
    opaque_id: &[u8; OPAQUE_ID_LEN],
    passphrase: Option<&str>,
    argon2: Argon2Params,
) -> Result<WrappedScope, SharingError> {
    let plaintext = cbor::to_canonical_vec(material)
        .map(Zeroizing::new)
        .map_err(|_| SharingError::Crypto("scope serialization failed"))?;
    let blob = seal_key_envelope(&link_wrap_key(link_secret, opaque_id), &plaintext);
    match passphrase {
        None => Ok(WrappedScope::LinkOnly { blob }),
        Some(pw) => {
            let wrapped = pwkdf::wrap_with(WrapPurpose::ShareScope, &blob, pw.as_bytes(), argon2)
                .map_err(|_| SharingError::Crypto("passphrase wrap failed"))?;
            Ok(WrappedScope::Passphrase { wrapped })
        }
    }
}

/// Open a link's encapsulated [`ScopeMaterial`] **client-side** — the recipient path.
///
/// When the link is passphrase-protected the caller must supply the
/// passphrase; the Argon2id unwrap runs **here, on the client**, and the passphrase is
/// never transmitted (SSoT: [Share Links] — Passphrase unwrap is client-side).
///
/// A recipient goes through [`ShareReader::unlock`], which first checks that `wrapped` is the one
/// the issuer signed.
///
/// [Share Links]: https://docs/design/share-links/
pub fn open_scope(
    wrapped: &WrappedScope,
    opaque_id: &[u8; OPAQUE_ID_LEN],
    link_secret: &[u8; LINK_SECRET_LEN],
    passphrase: Option<&str>,
) -> Result<ScopeMaterial, SharingError> {
    let blob = match wrapped {
        WrappedScope::LinkOnly { blob } => Zeroizing::new(blob.clone()),
        WrappedScope::Passphrase { wrapped } => {
            let pw = passphrase.ok_or(SharingError::PassphraseRequired)?;
            pwkdf::unwrap(WrapPurpose::ShareScope, wrapped, pw.as_bytes()).map_err(|error| {
                match error {
                    CryptoError::PasswordCost { .. } => SharingError::PassphraseCost,
                    _ => SharingError::WrongPassphrase,
                }
            })?
        }
    };
    let plaintext = open_key_envelope(&link_wrap_key(link_secret, opaque_id), &blob)
        .map_err(|_| SharingError::Crypto("scope decapsulation failed"))?;
    cbor::from_slice(&plaintext).map_err(|_| SharingError::Crypto("scope deserialization failed"))
}

/// Issues and revokes view-only share links on a trusted client — the seam
/// `lifecycle::Workspace` implements. Issuance encapsulates the scope's decryption
/// material around a fresh link secret; the optional passphrase adds the second,
/// client-side-unwrapped encapsulation layer.
pub trait ShareLinkIssuer {
    /// Issue a view-only link for `scope`, with its hidden photos or without, optionally
    /// expiring and/or passphrase-wrapped.
    fn create_link(
        &mut self,
        scope: ShareScope,
        hidden: HiddenAssets,
        expires_at: Option<String>,
        passphrase: Option<&str>,
    ) -> Result<ShareLink, SharingError>;

    /// Revoke a link; the serve path refuses it within its fail-closed cache window.
    fn revoke_link(&mut self, link: ShareLinkId) -> Result<(), SharingError>;
}

#[cfg(test)]
mod tests;
