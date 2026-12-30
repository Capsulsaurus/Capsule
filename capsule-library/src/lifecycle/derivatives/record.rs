//! The record of an asset's derivatives: their signed manifests, oldest first, as one CBOR array.
//!
//! A later version may add a tier, or sign a manifest in a schema of its own, without a new library
//! version. So each entry is read alone, and every one is written back with the bytes it was read
//! with, whether this build knows it or not. An entry that is of no version is damage, and then the whole record counts as lost: what it still
//! names is not all that was sent.

use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::cbor::{self, CanonicalError};
use capsule_core::crypto::provenance::{
    DerivativeManifest, DerivativeRole, Generator, RecordDecodeError,
};
use ciborium::Value;
use uuid::Uuid;

use crate::library::media_name::Record;

/// What is stored of the derivatives of one asset.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::lifecycle) struct DerivativeRecord(Vec<Entry>);

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    bytes: Vec<u8>,
    read: Read,
}

#[derive(Debug, Clone, PartialEq)]
enum Read {
    Known(Box<DerivativeManifest>),
    /// One that a newer version signed, with its tier, where this build knows that.
    Newer(Option<DerivativeRole>),
}

/// Why an entry is not one this build can use.
enum Unread {
    Newer(Option<DerivativeRole>),
    Damaged(String),
}

impl DerivativeRecord {
    pub(in crate::lifecycle) fn path(dir: &Path, asset_id: Uuid) -> PathBuf {
        Record::DerivativeManifests.path_in(dir, &asset_id)
    }

    /// The record of `asset_id` in `dir`. Empty where there is none, and where it is damaged but for
    /// the entries of a newer version that are whole.
    ///
    /// # Errors
    ///
    /// Why the file cannot be read. It may be whole, so a caller must not write over it.
    pub(in crate::lifecycle) fn read(dir: &Path, asset_id: Uuid) -> Result<Self, String> {
        let path = Self::path(dir, asset_id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("{} cannot be read: {error}", path.display())),
        };
        let (record, damage) = Self::decode(&bytes);
        if let Some(why) = damage {
            tracing::warn!(path = %path.display(), size = bytes.len(), why, "derivatives: the record is damaged; it counts as lost");
        }
        Ok(record)
    }

    /// Read `bytes`, and say what is damaged in them, if anything is.
    fn decode(bytes: &[u8]) -> (Self, Option<String>) {
        let (items, mut damage) = items_of(bytes);
        // A power cut can leave the size of a file without its bytes, which then read as zeros. A
        // record ends in a signature.
        if bytes.ends_with(&[0; 16]) {
            damage = damage.or_else(|| Some("it ends in zeros".to_owned()));
        }
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let read = match read_entry(item) {
                Ok(manifest) => Read::Known(Box::new(manifest)),
                Err(Unread::Newer(role)) => Read::Newer(role),
                Err(Unread::Damaged(why)) => {
                    damage = damage.or(Some(why));
                    continue;
                }
            };
            let bytes = item.to_vec();
            entries.push(Entry { bytes, read });
        }
        if damage.is_some() {
            entries.retain(|entry| matches!(entry.read, Read::Newer(_)));
        }
        (Self(entries), damage)
    }

    /// The bytes of the record. Each entry has the ones it was read or added with.
    pub(super) fn encode(&self) -> Result<Vec<u8>, CanonicalError> {
        let mut bytes = cbor::to_canonical_vec(&vec![0_u8; self.0.len()])?;
        // The head of an array of this length, without what is in it: each zero is one byte.
        bytes.truncate(bytes.len() - self.0.len());
        for entry in &self.0 {
            bytes.extend_from_slice(&entry.bytes);
        }
        Ok(bytes)
    }

    /// The manifests this build can read, oldest first.
    pub(in crate::lifecycle) fn manifests(&self) -> Vec<DerivativeManifest> {
        let known = self.0.iter().filter_map(|entry| match &entry.read {
            Read::Known(manifest) => Some((**manifest).clone()),
            Read::Newer(_) => None,
        });
        known.collect()
    }

    /// Whether a newer version signed something of the tier `role`. Only that version can go on with
    /// its chain or replace it.
    pub(super) fn is_newer(&self, role: DerivativeRole) -> bool {
        let is_of_role = |entry: &Entry| entry.read == Read::Newer(Some(role));
        self.0.iter().any(is_of_role)
    }

    /// Take the manifests out that `goes` names.
    pub(super) fn remove(&mut self, goes: impl Fn(DerivativeRole) -> bool) {
        self.0.retain(|entry| match &entry.read {
            Read::Known(manifest) => !goes(manifest.core.role),
            Read::Newer(_) => true,
        });
    }

    #[cfg(test)]
    pub(super) fn of(manifests: &[DerivativeManifest]) -> Self {
        let mut record = Self::default();
        for manifest in manifests {
            record.push(manifest.clone()).unwrap();
        }
        record
    }

    /// Add `manifest` after all that is there, none of which changes.
    pub(super) fn push(&mut self, manifest: DerivativeManifest) -> Result<(), CanonicalError> {
        let bytes = cbor::to_canonical_vec(&manifest)?;
        let read = Read::Known(Box::new(manifest));
        self.0.push(Entry { bytes, read });
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The items of the CBOR array `bytes` up to the first that is not whole, and what is wrong with the
/// rest.
fn items_of(bytes: &[u8]) -> (Vec<&[u8]>, Option<String>) {
    let not_an_array = || (Vec::new(), Some("it is no list of manifests".to_owned()));
    let Some((&head, rest)) = bytes.split_first() else {
        return (Vec::new(), Some("it is empty".to_owned()));
    };
    // The head of a canonical array: how many items it has, in the first byte or in those after it.
    let (count, mut rest) = match (head, rest) {
        (0x80..=0x97, rest) => (u16::from(head - 0x80), rest),
        (0x98, [count, rest @ ..]) => (u16::from(*count), rest),
        (0x99, [high, low, rest @ ..]) => (u16::from_be_bytes([*high, *low]), rest),
        _ => return not_an_array(),
    };
    let mut items = Vec::new();
    for _ in 0..count {
        let from = rest;
        if let Err(error) = ciborium::from_reader::<Value, _>(&mut rest) {
            return (items, Some(error.to_string()));
        }
        items.push(&from[..from.len() - rest.len()]);
    }
    let more = (!rest.is_empty()).then(|| "something follows the last manifest".to_owned());
    (items, more)
}

fn read_entry(item: &[u8]) -> Result<DerivativeManifest, Unread> {
    let error = match DerivativeManifest::decode(item) {
        Ok(manifest) => return Ok(manifest),
        Err(error) => error,
    };
    let value = ciborium::from_reader::<Value, _>(item).ok();
    let core = value.as_ref().and_then(|value| field(value, "core"));
    let is_unknown_to = |name: &str, reads: fn(&Value) -> bool| {
        let value = core.and_then(|core| field(core, name));
        value.is_some_and(|value| (value.is_text() || value.is_map()) && !reads(value))
    };
    let role = core.and_then(|core| field(core, "role")?.deserialized().ok());
    // The two closed sets in a manifest: a tier, and a kind of code that makes derivatives.
    let is_later = matches!(error, RecordDecodeError::Newer(_))
        || is_unknown_to("role", |role| role.deserialized::<DerivativeRole>().is_ok())
        || is_unknown_to("generator", |made_by| {
            made_by.deserialized::<Generator>().is_ok()
        });
    Err(if is_later {
        Unread::Newer(role)
    } else {
        Unread::Damaged(error.to_string())
    })
}

fn field<'a>(map: &'a Value, name: &str) -> Option<&'a Value> {
    let mut fields = map.as_map()?.iter();
    let (_, value) = fields.find(|(key, _)| key.as_text() == Some(name))?;
    Some(value)
}

#[cfg(test)]
mod tests;
