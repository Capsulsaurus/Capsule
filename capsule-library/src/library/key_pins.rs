//! The pinned attestation-key history of each server this library has pushed to (SSoT:
//! [Transfer — Durability: Custody Receipts](https://docs/design/transfer/durability/#custody-receipts)
//! — the client checks a receipt's signature **under the pinned key**).
//!
//! A server publishes its attestation keys at `/.well-known/capsule/attestation-keys` with an
//! append-only history, so a receipt signed before a rotation still verifies. A client that
//! trusted whatever each fetch returned would accept a receipt from anyone able to swap that
//! record — the server itself, or anything on the path to it. So the first fetch is pinned
//! (trust on first use) and every later fetch is checked against the pin:
//!
//! - **First contact** — nothing is pinned for the origin: the first published key is pinned, and
//!   every later one its predecessor signed in.
//! - **Unchanged** — every published key is already pinned: nothing is written.
//! - **Extended** — every pinned key is still published, and a pinned key signed the next one in:
//!   the new keys are appended to the pin, one verified link at a time.
//! - **Unverified** — a published key no pinned key vouches for: it is reported and not pinned, and
//!   nothing signed under it verifies until the user pins it ([`trust_attestation_key`]).
//! - **Rewritten** — a pinned key is no longer published (dropped, or replaced by another):
//!   [`KeyPinError::HistoryRewritten`], and the pin is left exactly as it was. There is no
//!   silent re-pin; a server that rotates *out* a key breaks the append-only contract.
//!
//! Which keys are pinned is compared by key, not by position: a server that republishes the same
//! history in another order has dropped nothing, and the pin keeps its own order.
//!
//! # The file
//!
//! `.library/attestation-keys.cbor` ([`attestation_key_pins_path`]) is canonical CBOR of a
//! versioned map from a server's canonical origin (`scheme://host[:port]`, as the caller
//! derives it) to the pinned keys' raw bytes. It is rewritten through a temporary sibling and a
//! rename, so a crash mid-write leaves the previous pin whole.
//!
//! # Backup and restore
//!
//! The pin rides the backup artifact verbatim ([`read_attestation_key_pins`]), so a restored
//! library keeps checking receipts under the keys it pinned rather than trusting whatever the
//! server publishes first after the restore. [`restore_attestation_key_pins`] folds a carried
//! pin into the library by the same append-only rule a fetch obeys, per origin: the union is
//! kept only where one history extends the other, and two histories that each hold a key the
//! other lacks are [`KeyPinError::HistoriesDiverge`], with neither overwritten.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor::{self, CanonicalError};
use capsule_core::crypto::attestation_keys::{AttestationKeyHistory, attestation_key_id};
use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::HybridVerifyingKey;
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

use crate::utils::paths::write_durable;

/// The pin file's schema version. A file stamped with another one is refused, never rewritten.
const PIN_FILE_VERSION: u8 = 1;

/// `.library/attestation-keys.cbor` — the pinned attestation-key history of every server this
/// library has contacted.
pub fn attestation_key_pins_path(root: &Path) -> PathBuf {
    root.join(".library").join("attestation-keys.cbor")
}

/// The on-disk shape of the pin file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PinFile {
    version: u8,
    /// Canonical origin → the pinned keys' raw bytes, in pinned order.
    servers: BTreeMap<String, Vec<ByteBuf>>,
}

/// What pinning a fetched history did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPinOutcome {
    /// Nothing was pinned for the origin; the first published key now is, and what follows it.
    FirstContact {
        /// How many keys were pinned.
        keys: usize,
    },
    /// No published key joined the pin; nothing was written.
    Unchanged,
    /// The published history extends the pin; the new keys were appended to it.
    Extended {
        /// How many keys were appended.
        added: usize,
    },
}

/// The pinned history a run verifies under, and how it got there.
#[derive(Debug, Clone)]
pub struct PinnedKeys {
    /// What this call did to the pin.
    pub outcome: KeyPinOutcome,
    /// Every pinned key for the origin, in pinned order, after this call.
    pub keys: Vec<HybridVerifyingKey>,
    /// The ids of the published keys that no pinned key signed in. They are not pinned, so a
    /// receipt under one of them is unverified.
    pub unverified: Vec<Hash32>,
}

/// Errors pinning or reading a server's attestation-key history.
#[derive(Debug, thiserror::Error)]
pub enum KeyPinError {
    /// The server no longer publishes a key this library pinned for it: its history was
    /// rewritten, not extended. The pin is unchanged and nothing the server signs is trusted.
    #[error(
        "the server at {origin} no longer publishes {missing} of the {pinned} attestation key(s) \
         pinned for it; its key history was rewritten, not extended, so its receipts are not trusted"
    )]
    HistoryRewritten {
        /// The canonical origin whose pin was contradicted.
        origin: String,
        /// How many pinned keys the server no longer publishes.
        missing: usize,
        /// How many keys were pinned.
        pinned: usize,
    },
    /// A backup carries a pinned history for an origin that neither extends nor is extended by
    /// the one this library pins: each holds a key the other lacks. Neither pin is trusted over
    /// the other, so the restore is refused and the library's pin is left exactly as it was.
    #[error(
        "the backup pins an attestation-key history for {origin} that diverges from this \
         library's: the backup holds {only_carried} key(s) this library does not pin, and this \
         library pins {only_local} key(s) the backup lacks"
    )]
    HistoriesDiverge {
        /// The canonical origin whose two pinned histories diverge.
        origin: String,
        /// How many keys only the backup's pin holds.
        only_carried: usize,
        /// How many keys only this library's pin holds.
        only_local: usize,
    },
    /// The server published no attestation key at all, so there is nothing to pin and nothing
    /// a receipt could verify under.
    #[error("the server at {origin} publishes no attestation key")]
    EmptyHistory {
        /// The canonical origin that published nothing.
        origin: String,
    },
    /// The pin file was written by a schema this build does not know.
    #[error("the attestation-key pin file has schema v{found}; this build reads v{supported}")]
    UnsupportedVersion {
        /// The version the file carries.
        found: u8,
        /// The version this build reads and writes.
        supported: u8,
    },
    /// A pinned key's bytes no longer decode as a key.
    #[error("a pinned attestation key for {origin} does not decode: {reason}")]
    CorruptPin {
        /// The canonical origin whose pin is corrupt.
        origin: String,
        /// Why the key did not decode.
        reason: String,
    },
    /// The pin file could not be decoded or encoded.
    #[error("attestation-key pin codec: {0}")]
    Codec(#[from] CanonicalError),
    /// A filesystem error reading or writing the pin file.
    #[error("attestation-key pin I/O: {0}")]
    Io(String),
}

/// A pin failure during a backup restore, as the backup error the restore reports: a diverged
/// history keeps its counts, everything else its message.
impl From<KeyPinError> for capsule_core::backup::BackupError {
    fn from(error: KeyPinError) -> Self {
        match error {
            KeyPinError::HistoriesDiverge {
                origin,
                only_carried,
                only_local,
            } => Self::AttestationKeyPinsDiverge {
                origin,
                only_carried,
                only_local,
            },
            other => Self::AttestationKeyPins(other.to_string()),
        }
    }
}

/// The pin file's raw bytes, or `None` when it is absent or empty.
fn read_pin_bytes(root: &Path) -> Result<Option<Vec<u8>>, KeyPinError> {
    match fs::read(attestation_key_pins_path(root)) {
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(KeyPinError::Io(e.to_string())),
    }
}

fn load_pin_file(root: &Path) -> Result<PinFile, KeyPinError> {
    match read_pin_bytes(root)? {
        Some(bytes) => decode_pin_file(&bytes),
        None => Ok(empty_pin_file()),
    }
}

/// Decode pin-file bytes, refusing another schema version and any key that does not decode.
fn decode_pin_file(bytes: &[u8]) -> Result<PinFile, KeyPinError> {
    let file: PinFile = cbor::from_slice(bytes)?;
    if file.version != PIN_FILE_VERSION {
        return Err(KeyPinError::UnsupportedVersion {
            found: file.version,
            supported: PIN_FILE_VERSION,
        });
    }
    Ok(file)
}

fn empty_pin_file() -> PinFile {
    PinFile {
        version: PIN_FILE_VERSION,
        servers: BTreeMap::new(),
    }
}

fn store_pin_file(root: &Path, file: &PinFile) -> Result<(), KeyPinError> {
    store_pin_bytes(root, &cbor::to_canonical_vec(file)?)
}

/// Write `bytes` as the pin file through a temporary sibling and a rename.
fn store_pin_bytes(root: &Path, bytes: &[u8]) -> Result<(), KeyPinError> {
    let path = attestation_key_pins_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| KeyPinError::Io(e.to_string()))?;
    }
    write_durable(&path, bytes).map_err(|e| KeyPinError::Io(e.to_string()))
}

fn decode_pin(origin: &str, pinned: &[ByteBuf]) -> Result<Vec<HybridVerifyingKey>, KeyPinError> {
    pinned
        .iter()
        .map(|bytes| {
            HybridVerifyingKey::from_bytes(bytes).map_err(|e| KeyPinError::CorruptPin {
                origin: origin.to_owned(),
                reason: e.to_string(),
            })
        })
        .collect()
}

/// The history pinned for `origin`, or `None` when this library has never contacted it.
pub fn load_pinned_attestation_keys(
    root: &Path,
    origin: &str,
) -> Result<Option<Vec<HybridVerifyingKey>>, KeyPinError> {
    let file = load_pin_file(root)?;
    file.servers
        .get(origin)
        .map(|pinned| decode_pin(origin, pinned))
        .transpose()
}

/// Check the history `origin` just `published` against the pin, extend the pin by what its own
/// keys vouch for, and return the pinned history every receipt from that server is verified
/// under.
///
/// Nothing pinned for `origin` pins the first key published ([`KeyPinOutcome::FirstContact`]). A
/// key that is not pinned is appended when the key published before it is pinned and signed it
/// in ([`AttestationKeyHistory::follows`]), one link at a time, so a chain of rotations is
/// followed in one fetch. Any other key is left out of the pin and listed in
/// [`PinnedKeys::unverified`]: receipts under it do not verify until the user pins it with
/// [`trust_attestation_key`].
///
/// Keys are compared by value, not position. A history missing a pinned key is
/// [`KeyPinError::HistoryRewritten`], and an empty one [`KeyPinError::EmptyHistory`]; a refusal
/// writes nothing.
#[tracing::instrument(skip(root, published), fields(published = published.keys.len()))]
pub fn pin_attestation_keys(
    root: &Path,
    origin: &str,
    published: &AttestationKeyHistory,
) -> Result<PinnedKeys, KeyPinError> {
    let Some(first) = published.keys.first() else {
        tracing::warn!("attestation-key pin: the server publishes no key");
        return Err(KeyPinError::EmptyHistory {
            origin: origin.to_owned(),
        });
    };

    let mut file = load_pin_file(root)?;
    let before = file
        .servers
        .get(origin)
        .map(|pinned| decode_pin(origin, pinned))
        .transpose()?;
    let mut keys = before.clone().unwrap_or_default();

    let missing = keys
        .iter()
        .filter(|key| !published.keys.iter().any(|entry| entry.key == **key))
        .count();
    if missing > 0 {
        tracing::warn!(
            missing,
            pinned = keys.len(),
            "attestation-key pin: a pinned key is no longer published; refusing"
        );
        return Err(KeyPinError::HistoryRewritten {
            origin: origin.to_owned(),
            missing,
            pinned: keys.len(),
        });
    }

    if before.is_none() {
        keys.push(first.key.clone());
    }
    let mut unverified = Vec::new();
    for (index, entry) in published.keys.iter().enumerate() {
        if keys.contains(&entry.key) {
            continue;
        }
        let vouched =
            index > 0 && keys.contains(&published.keys[index - 1].key) && published.follows(index);
        if vouched {
            keys.push(entry.key.clone());
        } else {
            let key_id = attestation_key_id(&entry.key);
            tracing::warn!(
                %key_id,
                active_from = %entry.active_from,
                "attestation-key pin: no pinned key signed this one in; not pinned"
            );
            unverified.push(key_id);
        }
    }

    let outcome = match &before {
        None => KeyPinOutcome::FirstContact { keys: keys.len() },
        Some(pinned) if pinned.len() == keys.len() => KeyPinOutcome::Unchanged,
        Some(pinned) => KeyPinOutcome::Extended {
            added: keys.len() - pinned.len(),
        },
    };
    if outcome == KeyPinOutcome::Unchanged {
        tracing::debug!(keys = keys.len(), "attestation-key pin: unchanged");
    } else {
        file.servers.insert(origin.to_owned(), encode_pin(&keys));
        store_pin_file(root, &file)?;
        tracing::info!(?outcome, keys = keys.len(), "attestation-key pin written");
    }
    Ok(PinnedKeys {
        outcome,
        keys,
        unverified,
    })
}

/// Pin `key` for `origin` because the user says to, without a succession: the way on when a
/// server lost its key and could not sign the next one in. The caller has shown the user the
/// key's id, and they compared it with one the operator gave them.
///
/// Answers whether the key was new to the pin.
#[tracing::instrument(skip(root, key), fields(key_id = %attestation_key_id(key)))]
pub fn trust_attestation_key(
    root: &Path,
    origin: &str,
    key: &HybridVerifyingKey,
) -> Result<bool, KeyPinError> {
    let mut file = load_pin_file(root)?;
    let pinned = file.servers.entry(origin.to_owned()).or_default();
    let bytes = ByteBuf::from(key.to_bytes());
    if pinned.contains(&bytes) {
        tracing::debug!("attestation-key pin: the key is already pinned");
        return Ok(false);
    }
    pinned.push(bytes);
    store_pin_file(root, &file)?;
    tracing::warn!(
        "attestation-key pin: a key was pinned on the user's word, without a succession"
    );
    Ok(true)
}

fn encode_pin(keys: &[HybridVerifyingKey]) -> Vec<ByteBuf> {
    keys.iter()
        .map(|key| ByteBuf::from(key.to_bytes()))
        .collect()
}

/// What folding a backup's pinned histories into this library did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPinRestoreOutcome {
    /// This library pinned nothing; the backup's pin file was written byte for byte.
    Restored {
        /// How many origins the restored pin covers.
        origins: usize,
    },
    /// Every history the backup carries is already pinned here, or extended by the pin here:
    /// nothing was written.
    Unchanged,
    /// This library's pin was extended with what the backup carries.
    Merged {
        /// Origins the backup pins that this library had never contacted.
        origins_added: usize,
        /// Keys appended to histories this library already pinned.
        keys_added: usize,
    },
    /// The backup's pin file has a schema newer than this build reads, so it was left out and
    /// nothing was written. A newer artifact still restores its assets on an older build; the
    /// library re-pins each server on its next contact, as one that never pinned it would.
    SkippedNewerSchema {
        /// The schema version the carried pin file declares.
        found: u8,
    },
}

/// Just the schema version of a pin file, read before the rest so a newer schema whose shape
/// this build cannot decode is recognised as newer rather than as corrupt.
#[derive(Deserialize)]
struct PinFileVersion {
    version: u8,
}

/// Refuse a pin file holding a key that does not decode.
fn check_pin_keys(file: &PinFile) -> Result<(), KeyPinError> {
    for (origin, pinned) in &file.servers {
        decode_pin(origin, pinned)?;
    }
    Ok(())
}

/// The pin file's bytes exactly as they are on disk, for the backup artifact to carry, or `None`
/// when this library has pinned nothing.
///
/// The bytes are checked first — this build's schema, and every key decodes — so an artifact
/// never carries a pin a restore would refuse.
pub fn read_attestation_key_pins(root: &Path) -> Result<Option<Vec<u8>>, KeyPinError> {
    let Some(bytes) = read_pin_bytes(root)? else {
        return Ok(None);
    };
    check_pin_keys(&decode_pin_file(&bytes)?)?;
    Ok(Some(bytes))
}

/// Fold the pin file a backup `carried` into this library's pin.
///
/// A library with no pin takes the carried file byte for byte
/// ([`KeyPinRestoreOutcome::Restored`]). Otherwise each origin is merged by the rule a fetch
/// obeys: an origin this library never contacted is pinned as carried; one whose pinned history
/// holds every carried key is kept as it is; one whose pinned keys are all carried, plus more, is
/// extended by the carried keys it lacks, in carried order. An origin where each side holds a key
/// the other lacks is [`KeyPinError::HistoriesDiverge`]. Every origin is checked before anything
/// is written, so a refusal — that one, or a carried file that does not decode — leaves the
/// library's pin exactly as it was.
///
/// A carried file stamped with a schema **newer** than this build reads is not refused: it is
/// skipped with a warning ([`KeyPinRestoreOutcome::SkippedNewerSchema`]), so a backup from a
/// newer build still restores here. A pin is never worth more than the assets it travels with.
/// Any other version, and anything that does not decode, is refused.
#[tracing::instrument(skip_all, fields(carried = carried.len()))]
pub fn restore_attestation_key_pins(
    root: &Path,
    carried: &[u8],
) -> Result<KeyPinRestoreOutcome, KeyPinError> {
    let (outcome, pin) = folded_pin(root, carried)?;
    if let Some(pin) = pin {
        store_pin_bytes(root, &pin)?;
    }
    Ok(outcome)
}

/// Whether [`restore_attestation_key_pins`] would take the pin file a backup `carried`. Nothing is
/// written.
///
/// # Errors
///
/// What that refuses it for.
pub fn check_attestation_key_pins(root: &Path, carried: &[u8]) -> Result<(), KeyPinError> {
    folded_pin(root, carried).map(drop)
}

/// This library's pin file with the one a backup `carried` folded in, or `None` when that changes
/// nothing.
fn folded_pin(
    root: &Path,
    carried: &[u8],
) -> Result<(KeyPinRestoreOutcome, Option<Vec<u8>>), KeyPinError> {
    use std::collections::btree_map::Entry;

    let PinFileVersion { version } = cbor::from_slice(carried)?;
    if version > PIN_FILE_VERSION {
        tracing::warn!(
            found = version,
            supported = PIN_FILE_VERSION,
            "attestation-key pin restore: the backup's pin has a newer schema; skipping it"
        );
        return Ok((
            KeyPinRestoreOutcome::SkippedNewerSchema { found: version },
            None,
        ));
    }
    let carried_file = decode_pin_file(carried)?;
    check_pin_keys(&carried_file)?;
    if carried_file.servers.is_empty() {
        tracing::debug!("attestation-key pin restore: the backup pins no origin");
        return Ok((KeyPinRestoreOutcome::Unchanged, None));
    }
    let Some(local_bytes) = read_pin_bytes(root)? else {
        let origins = carried_file.servers.len();
        return Ok((
            KeyPinRestoreOutcome::Restored { origins },
            Some(carried.to_vec()),
        ));
    };

    let mut local = decode_pin_file(&local_bytes)?;
    let (mut origins_added, mut keys_added) = (0usize, 0usize);
    for (origin, keys) in carried_file.servers {
        match local.servers.entry(origin) {
            Entry::Vacant(slot) => {
                slot.insert(keys);
                origins_added += 1;
            }
            Entry::Occupied(mut slot) => {
                let pinned = slot.get_mut();
                let only_local = pinned.iter().filter(|key| !keys.contains(key)).count();
                let only_carried: Vec<ByteBuf> = keys
                    .into_iter()
                    .filter(|key| !pinned.contains(key))
                    .collect();
                if only_local > 0 && !only_carried.is_empty() {
                    tracing::warn!(
                        origin = %slot.key(),
                        only_local,
                        only_carried = only_carried.len(),
                        "attestation-key pin restore: the histories diverge; refusing"
                    );
                    return Err(KeyPinError::HistoriesDiverge {
                        origin: slot.key().clone(),
                        only_carried: only_carried.len(),
                        only_local,
                    });
                }
                keys_added += only_carried.len();
                pinned.extend(only_carried);
            }
        }
    }

    if origins_added == 0 && keys_added == 0 {
        tracing::debug!("attestation-key pin restore: the backup's pin is already held");
        return Ok((KeyPinRestoreOutcome::Unchanged, None));
    }
    let outcome = KeyPinRestoreOutcome::Merged {
        origins_added,
        keys_added,
    };
    Ok((outcome, Some(cbor::to_canonical_vec(&local)?)))
}

#[cfg(test)]
mod tests;
