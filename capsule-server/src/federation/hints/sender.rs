//! What this server says about its own albums: one signed hint to each peer that holds a live
//! grant over an album that changed (design/federation/pull.md, H5; #1611).
//!
//! # A poll of the albums' heads, not a hook in every writer
//!
//! An album changes in many places: finalization, every lifecycle op, a purge, a hold. Each of
//! them moves the album's own sequence, so the sender compares each granted album's head with the
//! one it last saw, once a round. No writer can forget to call it, a burst of changes is one
//! hint, and a write never waits on a peer.
//!
//! # Best effort, on purpose
//!
//! A hint only makes a pull earlier: a lost one costs the album at most one pull interval. So
//! what was last seen is kept in memory, a head first seen is remembered and not told, and a
//! hint that failed is not sent again. A peer that did not take one is left alone for the rest
//! of the round, so one peer that is down or out of budget costs one request and not one per
//! album. Two replicas each send; the receiver's floor makes that one pull.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::instrument;

use super::HintClaim;
use crate::album::AlbumStore;
use crate::auth::OperationalKey;
use crate::federation::pull::remote::{PeerBackends, PeerClient, RemoteError, origin_of};
use crate::federation::pull::signer::fresh_nonce;
use crate::federation::{CapabilityFilter, CapabilityStore, PeerId};
use crate::index::AssetIndex;
use crate::store::{AlbumId, Clock};

/// The most bytes of a hint's answer that are read: it carries one instant, or a refusal.
const ANSWER_LIMIT: u64 = 64 * 1024;

/// What [`HintSender::new`] is built from.
#[derive(Debug)]
pub struct HintSenderParts {
    /// Who holds a live grant over what.
    pub capabilities: Arc<dyn CapabilityStore>,
    /// Whose each album is, which is how its sequence is read.
    pub albums: Arc<dyn AlbumStore>,
    /// Each album's head.
    pub index: Arc<dyn AssetIndex>,
    /// Signs every hint: this server's operational key, the one its peers pinned.
    pub signer: Arc<OperationalKey>,
    /// What executes a request to a peer.
    pub backends: PeerBackends,
    /// Dates every hint.
    pub clock: Arc<dyn Clock>,
    /// This server, as its own `server-info` names it.
    pub server_id: PeerId,
}

/// Tells peers which of the albums they were granted have news.
#[derive(Debug)]
pub struct HintSender {
    parts: HintSenderParts,
    /// The head each granted album had when it was last looked at.
    seen: Mutex<BTreeMap<AlbumId, u64>>,
}

impl HintSender {
    /// A sender over `parts` that has seen nothing.
    pub fn new(parts: HintSenderParts) -> Self {
        Self {
            parts,
            seen: Mutex::default(),
        }
    }

    /// Look at every granted album once and hint the holders of each one that moved. Answers
    /// how many hints were accepted.
    #[instrument(skip(self))]
    pub async fn round(&self) -> usize {
        let now = self.parts.clock.now();
        let granted = match self
            .parts
            .capabilities
            .live(&CapabilityFilter::All, now)
            .await
        {
            Ok(granted) => granted,
            Err(error) => {
                tracing::error!(%error, "the live grants could not be listed; no hint is sent");
                return 0;
            }
        };
        let mut holders: BTreeMap<AlbumId, BTreeSet<PeerId>> = BTreeMap::new();
        for grant in granted {
            holders
                .entry(grant.album_id)
                .or_default()
                .insert(grant.peer_id);
        }
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|album, _| holders.contains_key(album));

        let mut silent: BTreeSet<PeerId> = BTreeSet::new();
        let mut accepted = 0;
        for (album, peers) in holders {
            if !self.moved(&album).await {
                continue;
            }
            for peer in peers {
                if silent.contains(&peer) {
                    continue;
                }
                match self.send(&peer, &album).await {
                    Ok(()) => {
                        tracing::debug!(%peer, %album, "told a peer that an album has news");
                        accepted += 1;
                    }
                    Err(error) => {
                        tracing::info!(%peer, %album, %error, "a peer took no hint; it pulls on its own interval");
                        silent.insert(peer);
                    }
                }
            }
        }
        accepted
    }

    /// Whether `album`'s head moved since it was last looked at, remembering the new one.
    async fn moved(&self, album: &AlbumId) -> bool {
        let owner = match self.parts.albums.read(album).await {
            Ok(Some(record)) => record.owner_id,
            Ok(None) => return false,
            Err(error) => {
                tracing::error!(%error, %album, "a granted album could not be read");
                return false;
            }
        };
        let head = match self.parts.index.album_head_seq(&owner, album).await {
            Ok(head) => head,
            Err(error) => {
                tracing::error!(%error, %album, "a granted album's head could not be read");
                return false;
            }
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(album.clone(), head)
            .is_some_and(|last| last != head)
    }

    /// Send one hint.
    async fn send(&self, peer: &PeerId, album: &AlbumId) -> Result<(), RemoteError> {
        let origin = origin_of(peer).map_err(RemoteError::Malformed)?;
        PeerClient::new(
            self.parts.backends.of(peer),
            origin,
            self.parts.signer.clone(),
            self.parts.clock.clone(),
        )
        .hint(
            HintClaim {
                home_server: self.parts.server_id.as_str().to_owned(),
                recipient_server: peer.as_str().to_owned(),
                nonce: fresh_nonce(),
                album_id: album.as_str().to_owned(),
                sent_at: self.parts.clock.now().to_string(),
            },
            ANSWER_LIMIT,
        )
        .await
    }
}

#[cfg(test)]
mod tests;
