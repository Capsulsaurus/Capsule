//! What this library remembers of each album's epoch ledger, outside the ledger (SSoT:
//! [Write Authorization § Write Authority Interface]).
//!
//! A ledger is signed by the admin key it names itself. An earlier state of it verifies as well as
//! the newest one, and so does one that somebody signed again under a key of their own. So the key
//! and the highest epoch of each album are kept beside the keystore, and every ledger is held
//! against them before it is used. The keystore is written first and this record after it: a crash
//! between the two leaves the record behind, never ahead.
//!
//! It cannot tell that the whole of `.library/` was put back, and a library that is new to an album
//! has nothing to compare with.
//!
//! [Write Authorization § Write Authority Interface]: https://docs/design/cryptography/write-authorization/#write-authority-interface

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use capsule_core::cbor;
use capsule_core::crypto::authority::{Authority, SignedEpochLedger};
use capsule_core::crypto::hash::{Hash32, hash_bytes};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{LifecycleError, Result, Workspace};
use crate::utils::paths::write_durable;

/// The file under `.library/`.
pub(super) const SEEN_FILE: &str = "albums.seen.cbor";

/// What is remembered of one album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeenAlbum {
    /// The SHA-256 of the admin key's canonical encoding.
    admin: Hash32,
    /// The highest epoch its ledger attested.
    epoch: u32,
}

impl SeenAlbum {
    fn of(ledger: &SignedEpochLedger) -> Result<Self> {
        let key = cbor::to_canonical_vec(&ledger.admin_pub)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        Ok(Self {
            admin: hash_bytes(&key),
            epoch: ledger.ceiling,
        })
    }
}

/// Why a ledger that verifies is not used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum LedgerRefused {
    /// It ends before an epoch this library has seen.
    #[error("it ends at epoch {offered}, and this library has seen epoch {seen}")]
    Rewound { seen: u32, offered: u32 },
    /// It is signed under another admin key than the album's.
    #[error("it is signed under another admin key than the album's")]
    AnotherKey,
    /// What this library remembers does not read, which is no first contact.
    #[error("what this library remembers of its albums could not be read: {0}")]
    Unreadable(String),
}

/// What this library remembers of its albums' ledgers.
#[derive(Debug)]
pub(super) struct SeenAlbums(std::result::Result<BTreeMap<Uuid, SeenAlbum>, String>);

impl SeenAlbums {
    /// Hold `authority` of `album_id` against what is remembered. An album not seen before has
    /// nothing to be held against, and neither has one judged by its MLS group.
    pub(super) fn judge(
        &self,
        album_id: &Uuid,
        authority: &Authority,
    ) -> std::result::Result<(), LedgerRefused> {
        let unreadable = |why: &str| LedgerRefused::Unreadable(why.to_owned());
        let Some(ledger) = authority.as_reference() else {
            return Ok(());
        };
        let albums = self.0.as_ref().map_err(|why| unreadable(why))?;
        let Some(seen) = albums.get(album_id) else {
            return Ok(());
        };
        let offered =
            SeenAlbum::of(&ledger.to_ledger()).map_err(|error| unreadable(&error.to_string()))?;
        if offered.admin != seen.admin {
            return Err(LedgerRefused::AnotherKey);
        }
        if offered.epoch < seen.epoch {
            return Err(LedgerRefused::Rewound {
                seen: seen.epoch,
                offered: offered.epoch,
            });
        }
        Ok(())
    }
}

impl Workspace {
    /// What this library remembers, read from disk.
    pub(super) fn seen_albums(&self) -> SeenAlbums {
        let path = self.seen_albums_path();
        SeenAlbums(match fs::read(&path) {
            Ok(bytes) => cbor::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.to_string()),
        })
    }

    /// Remember the ledger of each album in use. Every one of them was held against the record when
    /// it was taken up, so nothing remembered is lowered or replaced.
    ///
    /// The keystore holds what is noted here already. A record that cannot be written therefore
    /// fails nothing: it stays behind, and the next open or write brings it up.
    pub(super) fn note_albums(&self) {
        if let Err(error) = self.write_seen_albums() {
            tracing::warn!(%error, "the albums' epochs could not be noted; an earlier ledger may pass until they are");
        }
    }

    fn write_seen_albums(&self) -> Result<()> {
        let mut albums = self.seen_albums().0.map_err(LifecycleError::Cbor)?;
        let before = albums.clone();
        for (album_id, authority) in &self.authorities {
            let Some(ledger) = authority.as_reference() else {
                continue;
            };
            let offered = SeenAlbum::of(&ledger.to_ledger())?;
            let seen = albums.entry(*album_id).or_insert_with(|| offered.clone());
            if seen.admin == offered.admin {
                seen.epoch = seen.epoch.max(offered.epoch);
            }
        }
        if albums == before {
            return Ok(());
        }
        let bytes = cbor::to_canonical_vec(&albums)
            .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
        write_durable(&self.seen_albums_path(), &bytes)
            .map_err(|error| LifecycleError::Io(error.to_string()))?;
        tracing::debug!(albums = albums.len(), "the albums' epochs are remembered");
        Ok(())
    }

    fn seen_albums_path(&self) -> PathBuf {
        self.root.join(".library").join(SEEN_FILE)
    }
}

#[cfg(test)]
mod tests;
