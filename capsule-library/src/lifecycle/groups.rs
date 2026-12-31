//! Aggregated federated albums — album-group assertions, their AMK-sealed op path,
//! and the local constituent view. The only `lifecycle` file that reaches [`capsule_core::federation`].

use capsule_core::cbor;
use capsule_core::crypto::encryption::{open_document, seal_document};
use capsule_core::crypto::keys::{Amk, AmkVersion, DocKind};
use capsule_core::federation::{
    AggregateAsset, AlbumGroupAssertion, AlbumGroupInvite, Constituent, MemberHint, mint_group_id,
};
use capsule_core::sidecar::Merged;
use uuid::Uuid;

use super::{
    AuthorRefusal, FeedRecords, LifecycleError, Result, Workspace, asset_is_deleted, now_rfc3339,
};

impl Workspace {
    // ── Aggregated federated albums ──────────────────────────────────────
    //
    // An album-group assertion is written into *this* workspace's own container album's
    // collaborative-metadata stream — a device-signed operation, AMK-sealed so no server ever
    // learns a group exists (zero new server surface). Reading the *other* constituents rides
    // the existing per-album feed/pull; the aggregate itself is a computed view.
    // SSoT: [Federation — Federated Shared Albums].
    //
    // [Federation — Federated Shared Albums]: https://docs/design/federation/#federated-shared-albums-aggregated-albums

    /// Create an aggregated album by minting a fresh `group_id` and writing this workspace's own
    /// `album_id` constituent's [`AlbumGroupAssertion`] (device-signed, stamped for LWW
    /// convergence). Returns the [`AlbumGroupInvite`] the creator hands to contributors — the
    /// `group_id` plus the creator's own constituent as a sibling hint. The interactive
    /// membership ceremony is not performed here; this produces the invite *data*.
    /// `home_server` is this constituent's origin identity.
    #[tracing::instrument(skip(self, group_name), fields(album_id = %album_id))]
    pub fn create_album_group(
        &mut self,
        album_id: Uuid,
        group_name: &str,
        home_server: &str,
    ) -> Result<AlbumGroupInvite> {
        self.album(&album_id)?; // must be an album this workspace holds keys for.
        let group_id = mint_group_id(crate::ambient::system_ids());
        let mut assertion = AlbumGroupAssertion::new(
            group_id,
            self.account.user_id,
            group_name,
            now_rfc3339(),
            self.account.device.device_id,
            vec![MemberHint {
                album_id,
                home_server: home_server.to_string(),
                unknown: Default::default(),
            }],
        );
        assertion.sign(&album_id, self.author(), self.device_signer.as_ref())?;
        self.hold_assertion(album_id, assertion);
        tracing::info!(%group_id, "album-group: created");
        Ok(AlbumGroupInvite {
            group_id,
            creator: self.account.user_id,
            group_name: group_name.to_string(),
            siblings: vec![MemberHint {
                album_id,
                home_server: home_server.to_string(),
                unknown: Default::default(),
            }],
        })
    }

    /// Join an existing group as a contributor: write this workspace's own `album_id` constituent's
    /// assertion (asserting the invite's `group_id`, seeded with the invite's siblings + this
    /// constituent), device-signed. Rides the existing album invite as data; the
    /// membership ceremony itself is not performed here. `home_server` is this constituent's
    /// origin.
    #[tracing::instrument(skip(self, invite), fields(album_id = %album_id, group_id = %invite.group_id))]
    pub fn join_album_group(
        &mut self,
        album_id: Uuid,
        invite: &AlbumGroupInvite,
        home_server: &str,
    ) -> Result<()> {
        self.album(&album_id)?;
        let mut assertion = invite.to_assertion(
            album_id,
            home_server,
            now_rfc3339(),
            self.account.device.device_id,
        );
        assertion.sign(&album_id, self.author(), self.device_signer.as_ref())?;
        self.hold_assertion(album_id, assertion);
        tracing::info!("album-group: joined");
        Ok(())
    }

    /// Rename the group, in a new version of the assertion of the creator's own `album_id`.
    /// Concurrent renames on two of the creator's devices converge by the register order.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when `album_id` asserts no group, and
    /// [`LifecycleError::NotGroupCreator`] on an account that did not create the group: the name
    /// it is shown under is its creator's.
    pub fn rename_album_group(&mut self, album_id: Uuid, new_name: &str) -> Result<()> {
        let author = self.author();
        let ts = now_rfc3339();
        let mut assertion = self
            .group_assertions
            .get(&album_id)
            .cloned()
            .ok_or_else(|| {
                LifecycleError::NotFound(format!("group assertion for album {album_id}"))
            })?;
        if assertion.creator != author.user_id {
            tracing::warn!(%album_id, creator = %assertion.creator, "album-group: rename refused; another account created the group");
            return Err(LifecycleError::NotGroupCreator(assertion.group_id));
        }
        assertion.rename(new_name, ts, author.device_id)?;
        assertion.sign(&album_id, author, self.device_signer.as_ref())?;
        tracing::info!(%album_id, version = assertion.version, "album-group: renamed");
        self.hold_assertion(album_id, assertion);
        Ok(())
    }

    /// Fold a peer constituent's assertion (read from the feed for `their_album_id`) into the
    /// reconciled local view: the newer version of the two, or a new one that holds what each had
    /// and the other did not, which this device signs when the album is its account's. If the
    /// local user already holds a reconciled assertion for that album it merges in place; otherwise
    /// the peer assertion is adopted verbatim. A peer assertion for a *different* group than an
    /// existing local one is refused (no cross-talk), and so is a version this device verified
    /// before and has since replaced or removed. Returns whether it was applied.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::UnverifiedDocument`] when `remote` does not verify under a device of
    /// `author`, the account whose album it is, and [`LifecycleError::UnknownAuthor`] when this
    /// device does not hold that account's devices ([`trust_author`](Self::trust_author)), and
    /// [`LifecycleError::UntrustedAuthor`] for a new one of an account that was ended.
    /// Nothing is merged.
    pub fn merge_album_group_assertion(
        &mut self,
        their_album_id: Uuid,
        remote: &AlbumGroupAssertion,
        author: &Uuid,
    ) -> Result<bool> {
        self.require_signed(&their_album_id, remote, author)?;
        let own = self.author();
        let seen = self
            .group_versions
            .get(&their_album_id)
            .cloned()
            .unwrap_or_default();
        let Some(mut local) = self.group_assertions.get(&their_album_id).cloned() else {
            // Left, and handed over again: an assertion that was removed does not come back.
            if seen.contains(&remote.version_hash()) {
                tracing::warn!(%their_album_id, "album-group: an assertion verified before the group was left was refused");
                return Ok(false);
            }
            self.hold_assertion(their_album_id, remote.clone());
            return Ok(true);
        };
        let Some(merged) = local.merge(remote, &seen) else {
            return Ok(false);
        };
        if merged == Merged::Combined && *author == own.user_id {
            local.sign(&their_album_id, own, self.device_signer.as_ref())?;
        }
        tracing::debug!(%their_album_id, version = local.version, ?merged, "album-group: assertion merged");
        self.group_versions
            .entry(their_album_id)
            .or_default()
            .insert(remote.version_hash());
        self.hold_assertion(their_album_id, local);
        Ok(merged != Merged::Stale)
    }

    /// Leave the group from this workspace's `album_id` constituent: **remove the assertion**, so
    /// the constituent drops out of every participant's aggregate on their next sync. Optionally
    /// `unshare` (bump the AMK epoch + rotate the write tier) to cut read access to the historical
    /// photos too — the honest limitation being that this only stops others from seeing *your*
    /// photos, never removes anyone else's constituent (a true group kick is the v2 problem).
    /// Returns whether an assertion was present to remove.
    ///
    /// To `unshare`, hand over what the account's feed holds. A rotation that is refused leaves the
    /// assertion in place.
    ///
    /// # Errors
    ///
    /// As [`rotate_epoch`](Self::rotate_epoch).
    #[tracing::instrument(skip(self, unshare), fields(album_id = %album_id, unshare = unshare.is_some()))]
    pub fn leave_album_group(
        &mut self,
        album_id: Uuid,
        unshare: Option<&FeedRecords>,
    ) -> Result<bool> {
        if let Some(feed) = unshare {
            self.rotate_epoch(album_id, feed)?;
        }
        let removed = self.group_assertions.remove(&album_id).is_some();
        tracing::info!(removed, "album-group: left");
        Ok(removed)
    }

    /// The reconciled group assertion for `album_id`, if the workspace holds one.
    pub fn album_group_assertion(&self, album_id: &Uuid) -> Option<&AlbumGroupAssertion> {
        self.group_assertions.get(album_id)
    }

    /// Seal `album_id`'s current group assertion into the AMK-sealed operation the op path carries
    /// — the wire bytes a server stores. AEAD-encrypted under the album's current-epoch AMK, so the
    /// server (and any non-member) learns nothing of the group: the plaintext `group_id`/name never
    /// appears in these bytes. This is the write half of the op path.
    ///
    /// An assertion this device signed under the account id it had before the server's names an
    /// account that is gone, and is signed again as it is emitted.
    pub fn seal_album_group_op(&self, album_id: &Uuid) -> Result<Vec<u8>> {
        let assertion = self.group_assertions.get(album_id).ok_or_else(|| {
            LifecycleError::NotFound(format!("group assertion for album {album_id}"))
        })?;
        let album = self.album(album_id)?;
        let amk = Amk::from_bytes(album.amks[&album.current_epoch]);
        let mut emitted = assertion.clone();
        if emitted.signature.is_none() || self.is_former_self(emitted.author().as_ref()) {
            emitted.sign(album_id, self.author(), self.device_signer.as_ref())?;
        }
        let plaintext =
            cbor::to_canonical_vec(&emitted).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        Ok(seal_document(
            &amk,
            AmkVersion(album.current_epoch),
            DocKind::GroupAssertion,
            album_id,
            &plaintext,
        )?)
    }

    /// Open an AMK-sealed group-assertion operation for `album_id` — the read half. Requires the
    /// album's AMK: a non-member (no AMK) physically cannot decrypt, which is exactly why a
    /// stranger's assertion can never inject itself into the view. Restricted to the current epoch.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Crypto`] when the album's AMK does not open `wire` as a group assertion,
    /// and what [`merge_album_group_assertion`](Self::merge_album_group_assertion) answers when
    /// what it opens to is not signed by a device of `author`.
    pub fn open_album_group_op(
        &self,
        album_id: &Uuid,
        wire: &[u8],
        author: &Uuid,
    ) -> Result<AlbumGroupAssertion> {
        let album = self.album(album_id)?;
        let amk = Amk::from_bytes(album.amks[&album.current_epoch]);
        let plaintext = open_document(&amk, DocKind::GroupAssertion, album_id, wire)?;
        let assertion: AlbumGroupAssertion =
            cbor::from_slice(&plaintext).map_err(|e| LifecycleError::Cbor(e.to_string()))?;
        self.require_signed(album_id, &assertion, author)?;
        Ok(assertion)
    }

    /// Build the [`Constituent`] view of one of this workspace's own albums for the aggregate
    /// renderer: it is a member (holds the AMK), carries its reconciled assertion (if any), and
    /// contributes its non-trashed assets keyed by capture time. `reachable` / `blocked` are the
    /// per-origin flags the caller supplies (own albums are normally reachable + unblocked).
    pub fn local_constituent(
        &self,
        album_id: Uuid,
        home_server: &str,
        reachable: bool,
        blocked: bool,
    ) -> Constituent {
        let assets = self
            .assets
            .values()
            .filter(|a| a.album_id == album_id && !asset_is_deleted(a))
            .map(|a| AggregateAsset {
                asset_id: a.asset_id,
                capture_timestamp: a.capture_utc,
            })
            .collect();
        Constituent {
            album_id,
            contributor: self.account.user_id,
            home_server: home_server.to_string(),
            is_member: true,
            assertion: self.group_assertions.get(&album_id).cloned(),
            reachable,
            blocked,
            assets,
        }
    }

    /// Hold `assertion` as `album_id`'s, and remember its version as verified.
    fn hold_assertion(&mut self, album_id: Uuid, assertion: AlbumGroupAssertion) {
        self.group_versions
            .entry(album_id)
            .or_default()
            .insert(assertion.version_hash());
        self.group_assertions.insert(album_id, assertion);
    }

    /// Refuse an assertion no device of the account `author` signed, and a new one of an account
    /// that was ended.
    fn require_signed(
        &self,
        album_id: &Uuid,
        assertion: &AlbumGroupAssertion,
        author: &Uuid,
    ) -> Result<()> {
        if assertion.verify(album_id, &self.author_directory(author)?) {
            let held = self
                .group_versions
                .get(album_id)
                .is_some_and(|versions| versions.contains(&assertion.version_hash()));
            if !held && self.author_ended(author)? {
                tracing::warn!(%album_id, %author, "album-group: the account was ended; nothing new is taken");
                return Err(LifecycleError::UntrustedAuthor {
                    user_id: *author,
                    reason: AuthorRefusal::Ended,
                });
            }
            return Ok(());
        }
        tracing::warn!(%album_id, %author, "album-group: assertion does not verify; refused");
        Err(LifecycleError::UnverifiedDocument(*album_id))
    }
}

#[cfg(test)]
mod tests;
