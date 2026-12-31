//! The device keystore: an [`Account`] (master key + user identity key + this device's
//! keys) and its encrypted-at-rest form [`AccountFile`].
//!
//! The master key is wrapped under a passphrase via [`pwkdf`], and the device identity private
//! keys are sealed under the master key (the design's "master key wraps device identity private
//! keys"). SSoT: [Cryptography — Keys].
//!
//! ## The DEK's classical half
//!
//! The design binds the **classical half** of each device key to a per-platform secure element.
//! For the Device Encryption Key that means ECDH-P256 inside a Secure Enclave / StrongBox / TPM,
//! composed with a software ML-KEM-768 half — the [`P256HybridDek`].
//! [`DeviceDek`] is the seam that puts it in a *real* account rather than only in the FFI smoke:
//! an account is created either [software-DEK](Account::create) (the fallback for hosts with no
//! element — explicitly retained by the design's "the software composition is what integrates
//! end-to-end today") or [hardware-DEK](Account::create_with_hardware_dek).
//!
//! The [`AccountFile`] records which, in [`DekBinding`]. Only the **software-sealed** half is
//! ever written: an X-Wing seed for the software DEK, the ML-KEM seed for the hardware one. The
//! hardware classical half is non-exportable by contract, so a hardware-bound account cannot be
//! unlocked without the element that holds it — [`AccountFile::unlock`] says so rather than
//! silently degrading to software, and [`AccountFile::unlock_with_element`] supplies it. That
//! asymmetry *is* the binding; without it the "hardware-bound" claim would be decorative.
//!
//! [Cryptography — Keys]: https://docs/design/cryptography/keys/

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use unicode_normalization::{UnicodeNormalization as _, is_nfc};
use uuid::Uuid;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use super::hardware::{HardwareKeyAgreement, HardwareSignerError};
use super::hybrid_sig::{HybridSigningKey, HybridVerifyingKey};
use super::kem::DekKeypair;
use super::kem_p256::P256HybridDek;
use super::master::{MasterKey, SealPurpose};
use crate::ambient::IdSource;
use crate::cbor;
use crate::crypto::primitives::{Argon2Params, DeviceTier};
use crate::crypto::{CryptoError, pwkdf};

/// This device's Device Encryption Key, in whichever of the two compositions the design allows.
///
/// Both expose the same two operations — publish a public encapsulation key, decapsulate a
/// ciphertext sealed to it — so every caller is agnostic to where the classical half lives. The
/// two byte formats are length-disjoint — X-Wing's [`DekKeypair`] and the P-256 hybrid's
/// [`P256HybridDek`] publish and accept different lengths — so a ciphertext for one is rejected
/// outright by the other rather than silently recovering a wrong secret.
pub enum DeviceDek {
    /// **Software fallback.** X-Wing (X25519 + ML-KEM-768), both halves in software. The
    /// composition every host can run, including those with no secure element and the TPM-1.2 /
    /// no-TPM tail the design excludes from hardware binding by name.
    Software(DekKeypair),
    /// **Hardware-bound.** P-256 ECDH inside the secure element + a software-sealed ML-KEM-768
    /// half ([`P256HybridDek`]). The private P-256 scalar never leaves hardware, so this
    /// variant cannot be reconstructed from the account file alone.
    Hardware(P256HybridDek),
}

impl DeviceDek {
    /// The published public encapsulation-key bytes a sender wraps to. `pk_M ‖ pk_X` (1216 bytes)
    /// for the software X-Wing DEK; `ek_M ‖ pk_P` (1249 bytes) for the hardware P-256 hybrid.
    pub fn public_bytes(&self) -> Vec<u8> {
        match self {
            Self::Software(dek) => dek.public_bytes(),
            Self::Hardware(dek) => dek.public_bytes(),
        }
    }

    /// Recover the 32-byte shared secret from a ciphertext sealed to [`public_bytes`](Self::public_bytes).
    /// For [`Hardware`](Self::Hardware) the classical half of this call happens **inside the
    /// element**, so it can fail on a cancelled biometric or a missing key.
    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; 32], CryptoError> {
        match self {
            Self::Software(dek) => dek.decapsulate(ciphertext),
            Self::Hardware(dek) => dek.decapsulate(ciphertext),
        }
    }

    /// Whether the classical half of this DEK lives in a secure element.
    pub fn is_hardware_bound(&self) -> bool {
        matches!(self, Self::Hardware(_))
    }

    /// How this DEK is recorded in the [`AccountFile`].
    pub fn binding(&self) -> DekBinding {
        match self {
            Self::Software(_) => DekBinding::Software,
            Self::Hardware(dek) => DekBinding::Hardware {
                key_alias: dek.key_alias().to_owned(),
            },
        }
    }

    /// The 32-byte software seed sealed under the master key: the X-Wing seed for
    /// [`Software`](Self::Software), the ML-KEM seed for [`Hardware`](Self::Hardware).
    fn sealed_seed(&self) -> Zeroizing<[u8; 32]> {
        match self {
            Self::Software(dek) => dek.to_seed_bytes(),
            Self::Hardware(dek) => dek.to_ml_seed_bytes(),
        }
    }
}

impl DeviceKeys {
    /// New software keys for a new device.
    #[must_use]
    pub fn generate(ids: IdSource<'_>) -> Self {
        Self {
            device_id: ids.uuid_v7(),
            dsk: HybridSigningKey::generate(),
            dek: DeviceDek::Software(DekKeypair::generate()),
        }
    }
}

impl std::fmt::Debug for DeviceDek {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Software(_) => f.write_str("DeviceDek::Software(****)"),
            Self::Hardware(dek) => {
                write!(f, "DeviceDek::Hardware(alias={}, ****)", dek.key_alias())
            }
        }
    }
}

/// Where the DEK's classical half lives, as recorded in the [`AccountFile`].
///
/// Persisted in the clear: it is a routing decision plus a lookup handle, never key material. It
/// is what lets `open` know an element must be attached *before* it tries — the alternative
/// (guess, fail to decapsulate later) turns a clear "attach the element" into an opaque
/// authentication error deep in a data-plane path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DekBinding {
    /// Both halves in software (X-Wing). The default, and what every account file
    /// that omits the field means.
    #[default]
    Software,
    /// The classical half is a hardware P-256 key under `key_alias`.
    Hardware {
        /// The secure element's alias for this device's P-256 key-agreement key.
        key_alias: String,
    },
}

/// This device's key material: a stable id, a hybrid Device Signing Key (DSK), and a
/// Device Encryption Key (DEK).
pub struct DeviceKeys {
    /// Stable per-device identifier (UUIDv7), published in the device directory.
    pub device_id: Uuid,
    /// Hybrid device signing key — signs asset manifests (`device_sig`).
    pub dsk: HybridSigningKey,
    /// Device encryption key (KEM) — receives key wraps. Software or hardware-bound; see
    /// [`DeviceDek`].
    pub dek: DeviceDek,
}

/// What an account keeps sealed under its master key beside the key itself: its identity key, and
/// the ids that were derived once and are never derived again.
///
/// Sealed twice, for two places: in the [`AccountFile`] and, for a recovered device, beside the
/// master-key escrow.
#[derive(Clone)]
pub struct AccountIdentity {
    /// The user identity key.
    pub key: HybridSigningKey,
    /// The default album's id. Derived from the account's **first** master key, so an account
    /// whose master key is replaced finds its album only here.
    pub default_album: Uuid,
    /// The keys that were in force before these.
    pub replaced: ReplacedKeys,
}

/// What an account keeps of the keys it replaced.
#[derive(Clone, Default)]
pub struct ReplacedKeys {
    /// The identity key replaced, while the replacement is not finished: a directory under it may
    /// still be the published one, and some of what the server stores may still be sealed under
    /// the last of [`masters`](Self::masters).
    pub unfinished: Option<HybridVerifyingKey>,
    /// Every master key the account had before, oldest first. They seal nothing. They open the
    /// drop keys of upload links made under them, which the server never lets change.
    pub masters: Vec<MasterKey>,
}

/// An account's two root secrets: what its recovery backup holds, or will.
#[derive(Clone)]
pub struct AccountKeys {
    /// The master key.
    pub master: MasterKey,
    /// What is sealed under it.
    pub identity: AccountIdentity,
}

impl AccountKeys {
    /// The identity in the form of [`Account::sealed_identity`].
    #[must_use]
    pub fn sealed_identity(&self, user_id: Uuid) -> Vec<u8> {
        self.identity
            .seal(&self.master, SealPurpose::IdentityEscrow { user_id })
    }
}

/// The sealed form of an [`AccountIdentity`], as canonical CBOR.
#[derive(Serialize, Deserialize, ZeroizeOnDrop)]
struct AccountIdentityFile {
    #[zeroize(skip)]
    default_album: Uuid,
    #[serde(with = "serde_bytes")]
    identity_key: Vec<u8>,
    /// [`ReplacedKeys::unfinished`], or empty.
    #[zeroize(skip)]
    #[serde(with = "serde_bytes", default, skip_serializing_if = "Vec::is_empty")]
    replaced_identity: Vec<u8>,
    /// [`ReplacedKeys::masters`], one after another.
    #[serde(with = "serde_bytes", default, skip_serializing_if = "Vec::is_empty")]
    replaced_masters: Vec<u8>,
}

impl AccountIdentity {
    /// The identity of a new account under `master`.
    fn generate(master: &MasterKey) -> Self {
        Self {
            key: HybridSigningKey::generate(),
            default_album: master.derive_default_album_id(),
            replaced: ReplacedKeys::default(),
        }
    }

    fn seal(&self, master: &MasterKey, purpose: SealPurpose) -> Vec<u8> {
        let plain = Zeroizing::new(
            cbor::to_canonical_vec(&AccountIdentityFile {
                default_album: self.default_album,
                identity_key: self.key.to_seed_bytes().to_vec(),
                replaced_identity: self
                    .replaced
                    .unfinished
                    .as_ref()
                    .map_or_else(Vec::new, HybridVerifyingKey::to_bytes),
                replaced_masters: self
                    .replaced
                    .masters
                    .iter()
                    .flat_map(|master| *master.as_bytes())
                    .collect(),
            })
            .expect("an account identity serializes"),
        );
        master.seal(purpose, &plain)
    }

    /// Open what [`seal`](Self::seal) made, or the bare 64-byte seed an earlier build sealed.
    /// That build derived the album's id from the master key and never replaced one, so deriving
    /// it here gives the same id.
    fn open(master: &MasterKey, purpose: SealPurpose, sealed: &[u8]) -> Result<Self, CryptoError> {
        let plain = master.open(purpose, sealed)?;
        if plain.len() == 64 {
            tracing::debug!("a sealed identity without a stored default album; deriving its id");
            return Ok(Self {
                key: HybridSigningKey::from_seed64(&*seed64(plain.as_slice())?),
                default_album: master.derive_default_album_id(),
                replaced: ReplacedKeys::default(),
            });
        }
        let file: AccountIdentityFile = cbor::from_slice(&plain)
            .map_err(|_| CryptoError::Malformed("sealed identity is not a known form"))?;
        let (masters, rest) = file.replaced_masters.as_chunks::<32>();
        if !rest.is_empty() {
            return Err(CryptoError::Malformed(
                "replaced master keys of a wrong length",
            ));
        }
        let unfinished = (!file.replaced_identity.is_empty())
            .then(|| HybridVerifyingKey::from_bytes(&file.replaced_identity))
            .transpose()?;
        Ok(Self {
            key: HybridSigningKey::from_seed64(&*seed64(file.identity_key.as_slice())?),
            default_album: file.default_album,
            replaced: ReplacedKeys {
                unfinished,
                masters: masters
                    .iter()
                    .map(|key| MasterKey::from_bytes(*key))
                    .collect(),
            },
        })
    }
}

/// A fully unlocked account in memory.
pub struct Account {
    /// The account owner's user id (UUIDv7).
    pub user_id: Uuid,
    /// The backed-up root key.
    pub master: MasterKey,
    /// The user identity key (root of signing trust). Signs the device directory.
    pub user_ik: HybridSigningKey,
    /// The default album's id, derived once and kept ([`AccountIdentity::default_album`]).
    pub default_album: Uuid,
    /// The keys that were in force before these ([`AccountIdentity::replaced`]).
    pub replaced: ReplacedKeys,
    /// This device's keys.
    pub device: DeviceKeys,
}

/// The encrypted-at-rest account: the master key wrapped under a passphrase, and the
/// device/identity private keys sealed under the master key. Safe to persist to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountFile {
    /// Account owner id.
    pub user_id: Uuid,
    /// This device's id.
    pub device_id: Uuid,
    /// Master key wrapped under the passphrase (Argon2id + AES-256-GCM).
    pub wrapped_master: pwkdf::WrappedSecret,
    /// The [`AccountIdentity`] sealed under the master key.
    #[serde(with = "serde_bytes")]
    pub sealed_ik: Vec<u8>,
    /// Device DSK seeds (64 bytes) sealed under the master key.
    #[serde(with = "serde_bytes")]
    pub sealed_dsk: Vec<u8>,
    /// The DEK's **software-sealed** 32-byte seed under the master key: the X-Wing seed for a
    /// software DEK, the ML-KEM-768 seed for a hardware-bound one. A hardware classical half is
    /// never here — it is non-exportable by contract.
    #[serde(with = "serde_bytes")]
    pub sealed_dek: Vec<u8>,
    /// Where the DEK's classical half lives. Absent in account files that predate
    /// hardware DEKs, which are software-DEK by construction — hence the `default`, which is
    /// what keeps every existing library on disk openable.
    #[serde(default)]
    pub dek_binding: DekBinding,
}

impl Account {
    /// Create a brand-new account with a fresh master key, user IK, and first device, using the
    /// **software** DEK composition. The fallback the design keeps for hosts with no secure
    /// element; [`create_with_hardware_dek`](Self::create_with_hardware_dek) is the bound form.
    ///
    /// The user and device ids are UUIDv7s minted from `ids`.
    pub fn create(ids: IdSource<'_>) -> Self {
        Self::generate(ids, DeviceDek::Software(DekKeypair::generate()))
    }

    /// Create a brand-new account whose **DEK's classical half is generated inside `element`**
    /// under `key_alias` and never leaves it. The ML-KEM-768
    /// half is drawn fresh here and sealed under the master key like any software seed.
    ///
    /// Fails only if the element refuses enrollment (unavailable, biometric cancelled, bad key) —
    /// deliberately *not* silently falling back to software, because a caller that asked for
    /// hardware binding and got software would believe a guarantee it does not have. A caller
    /// that wants best-effort binding probes the element first and calls
    /// [`create`](Self::create) itself.
    pub fn create_with_hardware_dek(
        ids: IdSource<'_>,
        element: Arc<dyn HardwareKeyAgreement>,
        key_alias: String,
    ) -> Result<Self, HardwareSignerError> {
        let ml_seed = Zeroizing::new(crate::crypto::rng::random_array::<32>());
        let dek = P256HybridDek::enroll(element, key_alias, &ml_seed)?;
        Ok(Self::generate(ids, DeviceDek::Hardware(dek)))
    }

    fn generate(ids: IdSource<'_>, dek: DeviceDek) -> Self {
        let master = MasterKey::generate();
        let identity = AccountIdentity::generate(&master);
        Self::from_parts(ids, ids.uuid_v7(), master, identity, dek)
    }

    /// The account `user_id` with `keys`, on the device that has `device`.
    #[must_use]
    pub fn with_device(user_id: Uuid, keys: AccountKeys, device: DeviceKeys) -> Self {
        Self {
            user_id,
            master: keys.master,
            user_ik: keys.identity.key,
            default_album: keys.identity.default_album,
            replaced: keys.identity.replaced,
            device,
        }
    }

    /// Assemble an account from **existing** account-level material on a **new** device: the
    /// account's `user_id`, its `master` key (e.g. recovered from the server escrow with
    /// [`recover_master_key`](crate::backup::recover_master_key)), and its identity
    /// (e.g. opened from a [sealed identity](Self::sealed_identity) with
    /// [`open_sealed_identity`](Self::open_sealed_identity)).
    ///
    /// Everything per-device is fresh: a new `device_id` and DSK, plus the caller's `dek`. A
    /// recovered device is a new device — it never resumes a lost device's keys, whose
    /// classical halves may have been hardware-bound and are gone with it. The `device_id` is a
    /// UUIDv7 minted from `ids`.
    pub fn from_parts(
        ids: IdSource<'_>,
        user_id: Uuid,
        master: MasterKey,
        identity: AccountIdentity,
        dek: DeviceDek,
    ) -> Self {
        Self {
            user_id,
            master,
            user_ik: identity.key,
            default_album: identity.default_album,
            replaced: identity.replaced,
            device: DeviceKeys {
                device_id: ids.uuid_v7(),
                dsk: HybridSigningKey::generate(),
                dek,
            },
        }
    }

    /// The account's [`AccountIdentity`] sealed under the master key for this
    /// account's id, in the form a client may store off-device (e.g. beside the master-key escrow).
    ///
    /// The user IK is drawn at random at account creation, not derived from the master key —
    /// rotating the master key must not rotate the identity, and the server pins the identity
    /// public key on the first directory publish. So a device that recovers only the
    /// master key would otherwise have to mint a *new* IK, which the server refuses for an
    /// account it has already anchored. This blob is a wrap *reachable from* the master key, not
    /// a second root: whoever recovers the master key opens it, nobody else can.
    pub fn sealed_identity(&self) -> Vec<u8> {
        self.identity().seal(
            &self.master,
            SealPurpose::IdentityEscrow {
                user_id: self.user_id,
            },
        )
    }

    fn identity(&self) -> AccountIdentity {
        AccountIdentity {
            key: self.user_ik.clone(),
            default_album: self.default_album,
            replaced: self.replaced.clone(),
        }
    }

    /// The account's root secrets as they stand.
    #[must_use]
    pub fn keys(&self) -> AccountKeys {
        AccountKeys {
            master: self.master.clone(),
            identity: self.identity(),
        }
    }

    /// New root secrets for this account, which name the present ones as replaced. Nothing changes
    /// until [`take_keys`](Self::take_keys).
    #[must_use]
    pub fn new_keys(&self) -> AccountKeys {
        let mut masters = self.replaced.masters.clone();
        masters.push(self.master.clone());
        AccountKeys {
            master: MasterKey::generate(),
            identity: AccountIdentity {
                key: HybridSigningKey::generate(),
                default_album: self.default_album,
                replaced: ReplacedKeys {
                    unfinished: Some(self.user_ik.verifying_key()),
                    masters,
                },
            },
        }
    }

    /// Put `keys` in force in this account.
    pub fn take_keys(&mut self, keys: AccountKeys) {
        self.master = keys.master;
        self.user_ik = keys.identity.key;
        self.default_album = keys.identity.default_album;
        self.replaced = keys.identity.replaced;
    }

    /// What `open` makes of the master key in force, or, until a replacement of it is
    /// [finished](ReplacedKeys::unfinished), of the one before.
    ///
    /// # Errors
    ///
    /// What `open` returned for the key in force, when neither works.
    pub fn open_either<T, E>(&self, open: impl Fn(&MasterKey) -> Result<T, E>) -> Result<T, E> {
        open(&self.master).or_else(|error| match self.replaced.masters.last() {
            Some(before) if self.replaced.unfinished.is_some() => open(before).map_err(|_| error),
            _ => Err(error),
        })
    }

    /// Open the [`sealed_identity`](Self::sealed_identity) blob of the account `user_id` under
    /// `master`.
    ///
    /// Returns [`CryptoError::Auth`] when `master` is not the key that sealed it, when it was
    /// sealed for another account or another purpose (e.g. an `AccountFile`'s device key), or
    /// when it was tampered with.
    pub fn open_sealed_identity(
        master: &MasterKey,
        user_id: Uuid,
        sealed: &[u8],
    ) -> Result<AccountIdentity, CryptoError> {
        AccountIdentity::open(master, SealPurpose::IdentityEscrow { user_id }, sealed)
    }

    /// The [`AccountIdentity`] as the account file of `user_id` stores it.
    fn sealed_account_identity(&self, user_id: Uuid) -> Vec<u8> {
        self.identity()
            .seal(&self.master, SealPurpose::AccountIdentity { user_id })
    }

    /// Encrypt the account for persistence: master under `passphrase` (cost = `tier`),
    /// identity/device private keys under the master key.
    pub fn to_file(&self, passphrase: &[u8], tier: DeviceTier) -> Result<AccountFile, CryptoError> {
        self.to_file_with(passphrase, tier.params())
    }

    /// As [`to_file`](Self::to_file) but with explicit Argon2id parameters (used by tests
    /// to avoid the multi-hundred-MiB production cost).
    ///
    /// Text is taken in its composed Unicode form (NFC), so that `café` is one passphrase however a
    /// keyboard types it.
    pub fn to_file_with(
        &self,
        passphrase: &[u8],
        params: Argon2Params,
    ) -> Result<AccountFile, CryptoError> {
        let device_id = self.device.device_id;
        Ok(AccountFile {
            user_id: self.user_id,
            device_id,
            wrapped_master: pwkdf::wrap_with(
                pwkdf::WrapPurpose::LibraryPassphrase,
                self.master.as_bytes(),
                composed(passphrase)
                    .as_deref()
                    .map_or(passphrase, Vec::as_slice),
                params,
            )?,
            sealed_ik: self.sealed_account_identity(self.user_id),
            sealed_dsk: self.master.seal(
                SealPurpose::DeviceSigning { device_id },
                self.device.dsk.to_seed_bytes().as_slice(),
            ),
            sealed_dek: self.master.seal(
                SealPurpose::DeviceEncryption { device_id },
                self.device.dek.sealed_seed().as_slice(),
            ),
            dek_binding: self.device.dek.binding(),
        })
    }
}

fn seed64(bytes: &[u8]) -> Result<Zeroizing<[u8; 64]>, CryptoError> {
    bytes
        .try_into()
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Malformed("sealed key seed wrong length"))
}

fn seed32(bytes: &Zeroizing<Vec<u8>>) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    bytes
        .as_slice()
        .try_into()
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Malformed("sealed key seed wrong length"))
}

/// `passphrase` in NFC, or `None` when it is that already or is no text.
fn composed(passphrase: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let typed = std::str::from_utf8(passphrase).ok()?;
    if is_nfc(typed) {
        return None;
    }
    // Room for the longest result, so that no copy of the secret is left where a string grew.
    let mut composed = Zeroizing::new(Vec::with_capacity(3 * passphrase.len()));
    for character in typed.nfc() {
        composed.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
    }
    Some(composed)
}

impl AccountFile {
    /// The key that `passphrase` makes for this file, and the master key it opens. The passphrase is
    /// taken as it was typed and then in NFC: a file from before [`Account::to_file_with`] composed it
    /// is under the bytes that were typed.
    fn unwrap_master(
        &self,
        passphrase: &[u8],
    ) -> Result<(pwkdf::UnlockKey, Zeroizing<Vec<u8>>), CryptoError> {
        let unwrap = |passphrase: &[u8]| {
            let key = self.wrapped_master.unlock_key(passphrase)?;
            let master = self.master_under(&key)?;
            Ok((key, master))
        };
        match unwrap(passphrase) {
            Err(CryptoError::Auth(why)) => match composed(passphrase) {
                Some(composed) => {
                    tracing::debug!("the passphrase does not open as typed; trying its NFC form");
                    unwrap(&composed)
                }
                None => Err(CryptoError::Auth(why)),
            },
            done => done,
        }
    }

    fn master_under(&self, key: &pwkdf::UnlockKey) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        pwkdf::unwrap_with_key(
            pwkdf::WrapPurpose::LibraryPassphrase,
            &self.wrapped_master,
            key,
        )
    }

    /// The key that opens this file in place of `passphrase`, for a computer that remembers the
    /// library.
    ///
    /// # Errors
    ///
    /// [`CryptoError::Auth`] when `passphrase` does not open the file, and
    /// [`CryptoError::PasswordCost`] when the file declares a refused cost.
    pub fn unlock_key(&self, passphrase: &[u8]) -> Result<pwkdf::UnlockKey, CryptoError> {
        self.unwrap_master(passphrase).map(|(key, _)| key)
    }

    /// As [`unlock`](Self::unlock), with the key that [`unlock_key`](Self::unlock_key) returned.
    ///
    /// # Errors
    ///
    /// Those of [`unlock`](Self::unlock). A key of an earlier or another file is
    /// [`CryptoError::Auth`].
    pub fn unlock_with_key(&self, key: &pwkdf::UnlockKey) -> Result<Account, CryptoError> {
        self.account_under(&self.master_under(key)?, None)
    }

    /// Rename this file to the account id `user_id`, re-sealing what is bound to that id.
    /// `account` is the file's own unlocked account, whose id the caller changes once the file is
    /// written.
    pub fn rebind(&mut self, account: &Account, user_id: Uuid) {
        self.user_id = user_id;
        self.sealed_ik = account.sealed_account_identity(user_id);
    }

    /// Seal the identity of `account`, this file's own under an unchanged master key, again.
    pub fn reseal_identity(&mut self, account: &Account) {
        self.sealed_ik = account.sealed_account_identity(self.user_id);
    }

    /// Whether `passphrase` opens this file, as [`unlock`](Self::unlock) would try it.
    ///
    /// # Errors
    ///
    /// [`CryptoError::PasswordCost`] when the file declares a refused cost.
    pub fn opens_with(&self, passphrase: &[u8]) -> Result<bool, CryptoError> {
        match self.unwrap_master(passphrase) {
            Ok(_) => Ok(true),
            Err(error @ CryptoError::PasswordCost { .. }) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Decrypt the account with `passphrase`. Returns [`CryptoError::Auth`] on a wrong
    /// passphrase (master unwrap fails) or tampering. The passphrase is tried as it is and then in
    /// NFC.
    ///
    /// A **hardware-bound** account ([`DekBinding::Hardware`]) cannot be unlocked this way — its
    /// DEK's classical half lives in an element this call was given no handle to — and returns
    /// [`CryptoError::Key`]. Use [`unlock_with_element`](Self::unlock_with_element).
    pub fn unlock(&self, passphrase: &[u8]) -> Result<Account, CryptoError> {
        self.unlock_with_element(passphrase, None)
    }

    /// As [`unlock`](Self::unlock), re-binding a [`DekBinding::Hardware`] account's DEK to
    /// `element` (the same secure element that enrolled it, e.g. a real Secure Enclave or a test
    /// mock). The alias comes from the file, so the caller supplies only the element.
    ///
    /// Passing an element for a software-DEK account is harmless and ignored: the binding
    /// recorded at creation decides, never the caller, so an attacker who can hand us an element
    /// cannot thereby move a software account onto a key they control.
    pub fn unlock_with_element(
        &self,
        passphrase: &[u8],
        element: Option<Arc<dyn HardwareKeyAgreement>>,
    ) -> Result<Account, CryptoError> {
        self.account_under(&self.unwrap_master(passphrase)?.1, element)
    }

    fn account_under(
        &self,
        master: &[u8],
        element: Option<Arc<dyn HardwareKeyAgreement>>,
    ) -> Result<Account, CryptoError> {
        let master: [u8; 32] = master
            .try_into()
            .map_err(|_| CryptoError::Malformed("master key wrong length"))?;
        let master = MasterKey::from_bytes(master);

        let (user_id, device_id) = (self.user_id, self.device_id);
        let identity = AccountIdentity::open(
            &master,
            SealPurpose::AccountIdentity { user_id },
            &self.sealed_ik,
        )?;
        let dsk = HybridSigningKey::from_seed64(&*seed64(
            &master.open(SealPurpose::DeviceSigning { device_id }, &self.sealed_dsk)?,
        )?);
        let dek_seed = seed32(&master.open(
            SealPurpose::DeviceEncryption { device_id },
            &self.sealed_dek,
        )?)?;
        let dek = match &self.dek_binding {
            DekBinding::Software => DeviceDek::Software(DekKeypair::from_seed(&dek_seed)),
            DekBinding::Hardware { key_alias } => {
                let element = element.ok_or(CryptoError::Key(
                    "this account's DEK is hardware-bound: a HardwareKeyAgreement element is \
                     required to unlock it",
                ))?;
                tracing::debug!(
                    device = %self.device_id,
                    key_alias = %key_alias,
                    "keystore unlock: re-binding the DEK's classical half to the secure element"
                );
                DeviceDek::Hardware(
                    P256HybridDek::enroll(element, key_alias.clone(), &dek_seed)
                        .map_err(|_| CryptoError::Key("hardware DEK re-binding failed"))?,
                )
            }
        };

        Ok(Account {
            user_id: self.user_id,
            master,
            user_ik: identity.key,
            default_album: identity.default_album,
            replaced: identity.replaced,
            device: DeviceKeys {
                device_id: self.device_id,
                dsk,
                dek,
            },
        })
    }
}

#[cfg(test)]
mod tests;
