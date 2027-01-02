//! View-only share links — the [`ShareLinkIssuer`] half of the workspace and the scope
//! material it encapsulates.

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::provenance::ManifestCore;
use capsule_core::sharing::{
    HiddenAssets, LinkKeys, RevocationRecord, ScopeKind, ScopeMaterial, ShareLink, ShareLinkId,
    ShareLinkIssuer, ShareLinkRecord, SharePublication, ShareScope, SharedAsset, SharingError,
    encapsulate_scope, generate_opaque_id, publish_share,
};
use capsule_core::sidecar::{ExportPrivacy, sidecar_for_export};
use uuid::Uuid;

use super::held_assets::stack_of;
use super::{AssetState, Workspace, asset_is_deleted, now_rfc3339};

impl Workspace {
    /// The issuer-held record for a share link, if this workspace issued it. Exposes the
    /// authoritative scope / expiry / revocation state the serving endpoint consults.
    pub fn share_link(&self, link: &ShareLinkId) -> Option<&ShareLinkRecord> {
        self.share_links.get(link)
    }

    /// Whether a link over `scope` would give out a hidden photo.
    #[must_use]
    pub fn shares_hidden(&self, scope: ShareScope, hidden: HiddenAssets) -> bool {
        let covered = self.covered_assets(scope, hidden).unwrap_or_default();
        covered
            .iter()
            .any(|asset| self.is_hidden_with_photo(&asset.asset_id))
    }

    /// How many hidden photos a link over `scope` leaves out, each stack counted once and an attached
    /// file with its photo. None when the scope is one asset.
    ///
    /// # Errors
    ///
    /// What [`shared_assets`](Self::shared_assets) returns.
    pub fn hidden_left_out(
        &self,
        scope: ShareScope,
        hidden: HiddenAssets,
    ) -> std::result::Result<usize, SharingError> {
        if hidden == HiddenAssets::Included || matches!(scope, ShareScope::Asset(_)) {
            return Ok(0);
        }
        let all = self.covered_assets(scope, HiddenAssets::Included)?;
        let left_out: BTreeSet<Uuid> = all
            .into_iter()
            .filter(|asset| self.is_hidden_with_photo(&asset.asset_id))
            .map(|asset| self.counts_as(&asset.asset_id))
            .collect();
        Ok(left_out.len())
    }

    /// The one thing a person counts `asset_id` as: the stack of its photo, or the photo.
    fn counts_as(&self, asset_id: &Uuid) -> Uuid {
        let photo = self.photo_of(asset_id).unwrap_or(*asset_id);
        let stack = self.assets.get(&photo).and_then(stack_of);
        stack.unwrap_or(photo)
    }

    /// Every address that a link gives a hidden photo out under, to compare with what the server says
    /// its links name (#2164). With `photos`, only those of these photos, each with its whole stack and
    /// the files attached to it. Under each address are the hidden files that have it, each with what a
    /// person counts it as: its stack, or else the photo it is attached to, or else itself.
    ///
    /// It has each address the file was ever signed under, because a link keeps the one of the day it
    /// was made. A hidden photo in the trash is in it for as long as it can be restored, because a link
    /// serves it until then. What a move to another album left behind is not: the photo is where it
    /// went, and only its mark there counts.
    ///
    /// A photo has one address in every album it is in. So a photo that is hidden in one album and
    /// shown in another is found in a link to either.
    #[must_use]
    pub fn hidden_files(&self, photos: Option<&[Uuid]>) -> BTreeMap<Hash32, BTreeMap<Uuid, Uuid>> {
        let now = jiff::Timestamp::now();
        let wanted: Option<BTreeSet<Uuid>> =
            photos.map(|photos| photos.iter().map(|id| self.counts_as(id)).collect());
        let mut files: BTreeMap<Hash32, BTreeMap<Uuid, Uuid>> = BTreeMap::new();
        for asset in self.assets.values() {
            let asset_id = asset.asset_id;
            let is_served = self
                .trash_entry(&asset_id)
                .is_none_or(|entry| !entry.departed && entry.is_restorable_at(now));
            if !is_served || !self.is_hidden_with_photo(&asset_id) {
                continue;
            }
            let photo = self.counts_as(&asset_id);
            if wanted
                .as_ref()
                .is_some_and(|wanted| !wanted.contains(&photo))
            {
                continue;
            }
            for record in asset.chain.records() {
                let address = record.manifest.core.ciphertext_hash;
                files.entry(address).or_default().insert(asset_id, photo);
            }
        }
        tracing::debug!(
            addresses = files.len(),
            "the addresses of hidden photos were gathered"
        );
        files
    }

    /// The assets a link over `scope` covers, in asset-id order: the one asset, or every asset of
    /// the album that is not in trash. An asset in trash is not shareable: asset scope refuses it,
    /// and album scope leaves it out. Album scope leaves a hidden photo out too, with its stack and the
    /// files attached to it, unless `hidden` includes them.
    fn covered_assets(
        &self,
        scope: ShareScope,
        hidden: HiddenAssets,
    ) -> std::result::Result<Vec<&AssetState>, SharingError> {
        match scope {
            ShareScope::Asset(asset_id) => {
                let asset = self
                    .assets
                    .get(&asset_id)
                    .ok_or(SharingError::ScopeUnavailable)?;
                if asset_is_deleted(asset) {
                    tracing::info!(%asset_id, "share link: an asset in trash is not shareable");
                    return Err(SharingError::ScopeUnavailable);
                }
                Ok(vec![asset])
            }
            ShareScope::Album(album_id) => {
                if !self.albums.contains_key(&album_id) {
                    return Err(SharingError::ScopeUnavailable);
                }
                let mut covered: Vec<&AssetState> = self
                    .assets
                    .values()
                    .filter(|asset| asset.album_id == album_id && !asset_is_deleted(asset))
                    .filter(|asset| {
                        hidden == HiddenAssets::Included
                            || !self.is_hidden_with_photo(&asset.asset_id)
                    })
                    .collect();
                covered.sort_by_key(|asset| asset.asset_id);
                Ok(covered)
            }
        }
    }

    /// The keys to encapsulate into a link over `scope`: the file key of each asset it covers now,
    /// and no album key, so an asset added later stays closed to the link (#1365).
    ///
    /// One key that cannot be recovered fails the whole link, rather than publish an album with an
    /// asset missing from it.
    fn scope_material(
        &self,
        scope: ShareScope,
        hidden: HiddenAssets,
    ) -> std::result::Result<ScopeMaterial, SharingError> {
        let mut material = ScopeMaterial {
            kind: match scope {
                ShareScope::Asset(_) => ScopeKind::Asset,
                ShareScope::Album(_) => ScopeKind::Album,
            },
            file_keys: std::collections::BTreeMap::new(),
        };
        for asset in self.covered_assets(scope, hidden)? {
            let asset_id = asset.asset_id;
            let album = self
                .albums
                .get(&asset.album_id)
                .ok_or(SharingError::ScopeUnavailable)?;
            let head = head_core(asset);
            let epoch = head.file_key_epoch().0;
            if !album.amks.contains_key(&epoch) {
                tracing::warn!(%asset_id, epoch, "share link: no album key of the asset's epoch");
                return Err(SharingError::ScopeUnavailable);
            }
            let file_key = self.original_file_key(album, head).map_err(|e| {
                tracing::warn!(%asset_id, error = %e, "share link: asset file key recovery failed");
                SharingError::Crypto("asset file key recovery failed")
            })?;
            material.file_keys.insert(asset_id, file_key.into());
        }
        Ok(material)
    }

    /// The per-asset records a link over `scope` covers (#622): for each asset, the key-free
    /// parameters a viewer needs to fetch its original's ciphertext and decrypt it under the
    /// opened scope, read off the asset's **head** manifest and signed sidecar, in asset-id order.
    ///
    /// Each record carries the asset's sidecar as it may cross the boundary: the
    /// [Privacy on Export] strip ([`sidecar_for_export`]) under `privacy`, the per-export
    /// choice the caller passes for this one link. The workspace never stores it, and its own
    /// sidecar is untouched.
    ///
    /// # Errors
    ///
    /// [`SharingError::ScopeUnavailable`] when the scope is not managed by this workspace, or an
    /// asset-scoped asset is in trash.
    ///
    /// [Privacy on Export]: https://docs/design/metadata/#privacy-on-export
    pub fn shared_assets(
        &self,
        scope: ShareScope,
        hidden: HiddenAssets,
        privacy: ExportPrivacy,
    ) -> std::result::Result<Vec<SharedAsset>, SharingError> {
        Ok(self
            .covered_assets(scope, hidden)?
            .into_iter()
            .map(|asset| {
                let head = head_core(asset);
                SharedAsset {
                    asset_id: asset.asset_id,
                    content_hash: head.ciphertext_hash,
                    content_type: asset.sidecar.content_type.clone(),
                    size: head.plaintext_size,
                    key_epoch: head.stream_id().key_epoch,
                    nonce_prefix: head.nonce_prefix,
                    sidecar: Some(sidecar_for_export(&asset.sidecar, privacy).to_canonical_vec()),
                }
            })
            .collect())
    }

    /// Everything the server needs to serve `link` (#622): the signed and sealed
    /// metadata record over [`shared_assets`](Self::shared_assets), its content address, the `serves`
    /// set, and for a passphrase link the wrapped secret — [`publish_share`] under the link's
    /// own keys, opaque id, scope encapsulation and expiry.
    ///
    /// Call it straight after [`create_link`](ShareLinkIssuer::create_link): the link holds the
    /// keys of what the scope covered then, so an asset added or shown again in between is listed but
    /// does not open.
    ///
    /// The record is sealed with a fresh nonce on every call, so two calls for one link yield
    /// two different `metadata_hash`es; publish once per link and register what that call
    /// returned.
    ///
    /// `privacy` is this export's [Privacy on Export] choice: every covered sidecar is stripped
    /// under it before the record is sealed, so the blob the server stores is already stripped.
    /// [`ExportPrivacy::default`] strips every row; an opt-in applies to this link only and is
    /// never stored.
    ///
    /// # Errors
    ///
    /// What [`shared_assets`](Self::shared_assets) and [`publish_share`] return.
    ///
    /// [Privacy on Export]: https://docs/design/metadata/#privacy-on-export
    #[tracing::instrument(skip(self, link), fields(opaque_id = %link.opaque_id_hex()))]
    pub fn publish_link(
        &self,
        link: &ShareLink,
        privacy: ExportPrivacy,
    ) -> std::result::Result<SharePublication, SharingError> {
        if privacy != ExportPrivacy::default() {
            tracing::info!(
                ?privacy,
                "share link: the issuer opted in to retain metadata"
            );
        }
        let assets = self.shared_assets(link.scope, link.hidden, privacy)?;
        let covered = assets.len();
        let publication = publish_share(
            &link.wrapped_scope,
            &link.keys,
            &link.opaque_id,
            link.expires_at.clone(),
            assets,
        )?;
        tracing::info!(
            covered,
            serves = publication.serves.len(),
            passphrase = link.is_passphrase_protected(),
            "share link: metadata record published"
        );
        Ok(publication)
    }
}

/// The manifest an asset's bytes are read under: the head of its provenance chain.
fn head_core(asset: &AssetState) -> &ManifestCore {
    &asset
        .chain
        .records()
        .last()
        .expect("provenance chain is never empty")
        .manifest
        .core
}

impl ShareLinkIssuer for Workspace {
    /// Issue a view-only share link: resolve the scope's decryption material, encapsulate
    /// it around fresh [`LinkKeys`] (and, if a passphrase is given, an Argon2id
    /// layer on top), draw a 128-bit opaque id, and record the link for revocation. The
    /// link's keys are returned to the caller and never persisted.
    fn create_link(
        &mut self,
        scope: ShareScope,
        hidden: HiddenAssets,
        expires_at: Option<String>,
        passphrase: Option<&str>,
    ) -> std::result::Result<ShareLink, SharingError> {
        let material = self.scope_material(scope, hidden)?;
        let keys = LinkKeys::generate();
        let opaque_id = generate_opaque_id();
        let wrapped_scope = encapsulate_scope(
            &material,
            &keys.secret,
            &opaque_id,
            passphrase,
            self.argon2_params,
        )?;
        let link_id = ShareLinkId(Uuid::now_v7());
        let created_at = now_rfc3339();
        self.share_links.insert(
            link_id,
            ShareLinkRecord {
                link_id,
                opaque_id,
                scope,
                wrapped_scope: wrapped_scope.clone(),
                expires_at: expires_at.clone(),
                created_at,
                revocation: None,
            },
        );
        Ok(ShareLink {
            link_id,
            opaque_id,
            scope,
            hidden,
            keys,
            wrapped_scope,
            expires_at,
        })
    }

    /// Publish a revocation record for `link`; the serve path then refuses it. Revoking an
    /// unknown link is [`SharingError::NotFound`]; revoking an already-revoked link is
    /// idempotent (the original revocation timestamp is kept).
    fn revoke_link(&mut self, link: ShareLinkId) -> std::result::Result<(), SharingError> {
        let record = self
            .share_links
            .get_mut(&link)
            .ok_or(SharingError::NotFound)?;
        if record.revocation.is_none() {
            record.revocation = Some(RevocationRecord {
                link_id: link,
                revoked_at: now_rfc3339(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
