//! Organization: the trash state machine ([`trash`]), the culling workflow
//! (flag → filter → sweep), and stack membership + derived group cull state.

use std::collections::{BTreeSet, HashSet};

use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::provenance::Action;
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::sidecar_v1::{CullFlag, StackMembership, StackRole};
use capsule_core::sidecar::{
    Merged, Region, RegionShape, STACK_DOC_SCHEMA_V1, StackDocV1, live_region, normalize_label,
    write_region,
};
use uuid::Uuid;

use super::album::{
    read_doc_file, remember_version, remove_label, seen_versions, stack_doc_path, write_record,
};
use super::held_assets::{marked_hidden, stack_of};
use super::{AssetState, LifecycleError, Result, Workspace, asset_is_deleted};
use crate::library::rebuild::write_stack;
use crate::stacks::{Member, stands_for};

mod bulk;
pub(super) mod trash;

pub use bulk::{
    BULK_CAP, BulkChange, BulkVerb, CULL_BATCH, CullChange, CullPlan, CullSelection, Uneditable,
};
pub use trash::{
    DEFAULT_RETENTION_DAYS, FETCH_STAGING_DIR, FeedDrain, PurgeOutcome, PurgeSizes, TrashEntry,
    fetch_staging_name,
};

impl Workspace {
    // ── Culling workflow ────────────────────────────────────────────────
    //
    // The client review pass: flag → filter → act. Flagging writes the trinary `cull` LWW
    // register as a signed `metadata-update` (never touches bytes, fully reversible); the
    // reject-sweep batch-moves flagged rejects to trash — the *only* destructive step, soft
    // per retention like any delete. Group cull state is *derived* from members (owner:
    // [Organization — Culling]), never stored, so it cannot diverge from the per-asset flags.
    //
    // [Organization — Culling]: https://docs/design/organization/#culling

    /// Flag an asset for culling: write the trinary [`CullFlag`] LWW register and emit a
    /// `metadata-update`. `Neutral` clears a prior flag — flagging is fully reversible and
    /// never touches asset bytes. Concurrent flags from two devices converge by the register order.
    pub fn set_cull(&mut self, asset_id: &Uuid, flag: CullFlag) -> Result<()> {
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            s.cull.set(flag, stamp);
        })
    }

    /// The asset's current culling flag — [`CullFlag::Neutral`] if never flagged or the asset
    /// is unknown (the wire-absent default).
    pub fn cull_flag(&self, asset_id: &Uuid) -> CullFlag {
        self.assets
            .get(asset_id)
            .and_then(|a| a.sidecar.cull.get().copied())
            .unwrap_or_default()
    }

    /// The cull-**filtered** view: managed, non-trashed assets currently carrying `flag`
    /// (sorted for determinism). Filtering by [`CullFlag::Neutral`] returns the never-flagged
    /// assets too, since an unwritten register reads as `Neutral`. A file attached to a photo is
    /// not among them: it is not culled for itself.
    pub fn assets_by_cull(&self, flag: CullFlag) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self
            .assets
            .values()
            .filter(|a| {
                a.sidecar.cull.get().copied().unwrap_or_default() == flag && !asset_is_deleted(a)
            })
            .map(|a| a.asset_id)
            .filter(|id| self.photo_of(id).is_none())
            .collect();
        ids.sort();
        ids
    }

    // ── Hidden assets ─────────────────────────────────────────────
    //
    // Hiding is metadata, never a copy or a move: the `hidden` LWW register is written into the
    // signed sidecar as a `metadata-update`, so it is durable, reversible, and survives a
    // `rebuild_index`. Every default projection excludes a hidden asset; the gated Hidden view
    // ([`GateKeeper::query_hidden`](crate::library::auth_gate::GateKeeper::query_hidden)) is the
    // only surface that serves it (owner: [Organization — Hidden Assets]).
    //
    // [Organization — Hidden Assets]: https://docs/design/organization/#hidden-assets

    /// Hide (`true`) or unhide (`false`) an asset: write the `hidden` LWW register and emit a
    /// `metadata-update`. Concurrent writes from two devices converge by the register order.
    ///
    /// The index row is refreshed by the same `append_lifecycle` write, so the asset leaves the
    /// default projections and enters the gated Hidden view immediately — no rebuild required.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id))]
    pub fn set_hidden(&mut self, asset_id: &Uuid, hidden: bool) -> Result<()> {
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            s.hidden.set(hidden, stamp);
        })
    }

    /// Whether an asset is hidden: it is marked so, or another file of its stack is that is not in the
    /// trash, because a stack is hidden as a whole. `false` for an unknown asset. Every view, export and
    /// link asks this, and not the asset's own mark
    /// ([Organization — Hidden Assets](https://docs/design/organization/#hidden-assets)).
    pub fn is_hidden(&self, asset_id: &Uuid) -> bool {
        self.assets
            .get(asset_id)
            .is_some_and(|asset| self.counts_as_hidden(asset))
    }

    /// [`is_hidden`](Self::is_hidden) of a state that may not be held yet.
    pub(super) fn counts_as_hidden(&self, asset: &AssetState) -> bool {
        marked_hidden(asset) || stack_of(asset).is_some_and(|stack| self.assets.has_hidden(&stack))
    }

    /// `next`, with the hidden mark on every file of a hidden stack that a file joins or leaves, the
    /// trash included, so that the mark is never lost with the one file that had it. A file that cannot
    /// be edited here is left out: it counts as hidden while another of its stack is.
    pub(super) fn with_stacks_hidden(&mut self, next: Vec<AssetState>) -> Result<Vec<AssetState>> {
        let mut unmarked = BTreeSet::new();
        for asset in &next {
            let Some(before) = self.assets.get(&asset.asset_id) else {
                continue;
            };
            let (from, to) = (stack_of(before), stack_of(asset));
            if from == to && asset_is_deleted(before) == asset_is_deleted(asset) {
                continue;
            }
            let brings = marked_hidden(asset) && !asset_is_deleted(asset);
            for stack in [from, to].into_iter().flatten() {
                if self.assets.has_hidden(&stack) || (brings && to == Some(stack)) {
                    unmarked.insert(asset.asset_id);
                    unmarked.extend(self.assets.ids_of(&stack));
                }
            }
        }
        if unmarked.is_empty() {
            return Ok(next);
        }
        // What `next` says is held meanwhile, so that a mark is a record on top of it.
        let mut order: Vec<Uuid> = Vec::with_capacity(next.len());
        let mut held = Vec::with_capacity(next.len());
        for asset in next {
            order.push(asset.asset_id);
            held.extend(self.assets.insert(asset.asset_id, asset));
        }
        let mut marked = Ok(());
        for id in unmarked {
            if marked_hidden(&self.assets[&id]) || self.has_departed(&id) {
                continue;
            }
            if let Err(error) = self.ensure_writable(&id) {
                tracing::warn!(asset_id = %id, %error, "a file of a hidden stack cannot be marked hidden here");
                continue;
            }
            let state = self.next_stamp(&id).and_then(|stamp| {
                self.next_state(&id, Action::MetadataUpdate, None, |s, _| {
                    s.hidden.set(true, stamp);
                })
            });
            match state {
                Ok(state) => {
                    tracing::debug!(asset_id = %id, "stack: a file is marked hidden with its stack");
                    let before = self.assets.insert(id, state);
                    if !order.contains(&id) {
                        order.push(id);
                        held.extend(before);
                    }
                }
                Err(error) => {
                    marked = Err(error);
                    break;
                }
            }
        }
        let next = order.iter().map(|id| self.assets[id].clone()).collect();
        for before in held {
            self.assets.insert(before.asset_id, before);
        }
        marked.map(|()| next)
    }

    /// Whether `asset_id` is in the trash because it was moved to another album.
    pub(super) fn has_departed(&self, asset_id: &Uuid) -> bool {
        self.trash_entry(asset_id)
            .is_some_and(|entry| entry.departed)
    }

    /// Set (or clear, with `None`) this asset's stack membership (LWW register) and emit a
    /// `metadata-update`. The companion write to [`group_cull_state`](Self::group_cull_state):
    /// a stack is the set of assets sharing a `stack_id`, and grouping converges by the same order as
    /// every register.
    pub fn set_stack_membership(
        &mut self,
        asset_id: &Uuid,
        membership: Option<StackMembership>,
    ) -> Result<()> {
        if let Some(m) = &membership {
            self.check_stack_album(asset_id, m.stack_id)?;
        }
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            s.stack_membership.set(membership, stamp);
        })
    }

    /// Put `asset_id` into a stack as `membership` says, and let it stand for the stack in place of the
    /// members `before`. Written as one, so that at every moment one member is shown.
    ///
    /// # Errors
    ///
    /// Those of [`set_stack_membership`](Self::set_stack_membership). Nothing has changed then.
    pub(crate) fn stand_for_stack(
        &mut self,
        asset_id: &Uuid,
        membership: StackMembership,
        before: &[Uuid],
    ) -> Result<()> {
        self.check_stack_album(asset_id, membership.stack_id)?;
        let stamp = self.next_stamp(asset_id)?;
        let mut next = vec![
            self.next_state(asset_id, Action::MetadataUpdate, None, |s, _| {
                s.stack_membership.set(Some(membership), stamp);
            })?,
        ];
        for id in before {
            let stamp = self.next_stamp(id)?;
            next.push(self.next_state(id, Action::MetadataUpdate, None, |s, _| {
                if let Some(Some(mut held)) = s.stack_membership.get().cloned() {
                    held.role = StackRole::Member;
                    s.stack_membership.set(Some(held), stamp);
                }
            })?);
        }
        self.commit_states(next)
    }

    /// Refuse a join that would split `stack_id` across container albums: every member of a
    /// stack belongs to one album (owner: [Organization — Labels]), the one whose AMK seals
    /// the stack's label record.
    ///
    /// [Organization — Labels]: https://docs/design/organization/#labels
    fn check_stack_album(&self, asset_id: &Uuid, stack_id: Uuid) -> Result<()> {
        let asset_album = self
            .assets
            .get(asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?
            .album_id;
        let stack_album = match self.stack_album(stack_id) {
            Ok(album) => album,
            Err(LifecycleError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if stack_album == asset_album {
            Ok(())
        } else {
            tracing::warn!(
                stack_id = %stack_id,
                stack_album = %stack_album,
                asset_album = %asset_album,
                "stack join refused: it would split the stack across albums"
            );
            Err(LifecycleError::StackAlbumMismatch {
                stack_id,
                stack_album,
                asset_album,
            })
        }
    }

    /// Where `asset_id` is in its stack. Its role is primary when it is the member that is shown, which
    /// is the one the register names unless that is in the trash or gone
    /// ([Organization — Asset Stacking]). `None` in no stack.
    ///
    /// [Organization — Asset Stacking]: https://docs/design/organization/#asset-stacking
    #[must_use]
    pub fn stack_place(&self, asset_id: &Uuid) -> Option<StackMembership> {
        let asset = self.assets.get(asset_id)?;
        let mut place = asset.sidecar.stack_membership.get()?.clone()?;
        if self.assets.stands_for(&place.stack_id, None) == Some(*asset_id) {
            place.role = StackRole::Primary;
        } else if place.role == StackRole::Primary {
            place.role = StackRole::Member;
        }
        Some(place)
    }

    /// Show the member of `stack` that stands for it in the index, and tell how many rows that
    /// changed.
    pub(super) fn show_one_of(&self, stack: &Uuid) -> rusqlite::Result<usize> {
        let Some(shown) = self.assets.stands_for(stack, None) else {
            return Ok(0);
        };
        let db = &self.library.db;
        db.show_of_stack(&stack.to_string(), &shown.to_string())
    }

    /// Bring the rows of every stack in line with the signed files. An index that an earlier build
    /// wrote, or that was made again from a part of the files, may show another member, none or two. One
    /// that refused a row, or an import that was cut before it wrote the stack, leaves a member without
    /// a row or with the role it had: the rows of such a stack are written anew, as a rebuild does.
    ///
    /// Cheap where nothing is wrong: it reads no file, and one statement reads the rows of all members. A failure
    /// is a warning, and the next open tries again. Returns whether the index is in line now.
    pub(super) fn reconcile_stacks(&self) -> bool {
        let shown: rusqlite::Result<usize> = self.library.db.with_transaction(|| {
            let db = &self.library.db;
            let indexed = db.stack_roles()?;
            let mut rows = 0;
            for stack in self.assets.stacks() {
                let members = self.assets.members_of(stack);
                let is_indexed = |member: &Member<'_>| {
                    let role = member.sidecar.stack_membership.get().and_then(Option::as_ref);
                    let is_primary = role.is_some_and(|stack| stack.role == StackRole::Primary);
                    let row = indexed.get(&(*stack, member.sidecar.uuid));
                    row.is_some_and(|(indexed, ..)| *indexed == is_primary)
                };
                for member in &members {
                    let id = member.sidecar.uuid;
                    let is_hidden = self.is_hidden(&id);
                    // One that the index has in no stack yet may have a row all the same.
                    let row = indexed.get(&(*stack, id));
                    if row.is_none_or(|(.., indexed)| *indexed == Some(!is_hidden)) {
                        db.update_asset_hidden(&id.to_string(), is_hidden)?;
                        rows += 1;
                    }
                }
                if !members.iter().all(is_indexed) {
                    tracing::debug!(%stack, members = members.len(), "reconcile: the rows of a stack are not those of the signed files");
                    write_stack(db, stack, &members, true)?;
                    rows += members.len();
                    continue;
                }
                let shown = stands_for(members.iter().copied());
                let is_shown_right = |member: &Member<'_>| {
                    let id = member.sidecar.uuid;
                    let row = indexed.get(&(*stack, id));
                    row.and_then(|(_, is_behind, _)| *is_behind) == Some(shown != Some(id))
                };
                // A statement for each stack would be most of the work where nothing is wrong.
                if !members.iter().all(is_shown_right) {
                    rows += self.show_one_of(stack)?;
                }
            }
            Ok(rows)
        });
        match shown {
            Ok(0) => tracing::debug!("reconcile: the index has each stack as the signed files do"),
            Ok(rows) => {
                tracing::info!(rows, "reconcile: rows of stacks were written again");
            }
            Err(error) => {
                tracing::warn!(%error, "reconcile: the rows of stacks may not be those of the signed files");
                return false;
            }
        }
        true
    }

    /// The non-trashed members of `stack_id` (assets whose current sidecar stack membership
    /// points at it), sorted.
    fn stack_members(&self, stack_id: Uuid) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self
            .assets
            .values()
            .filter(|a| self.membership_stack_id(a) == Some(stack_id) && !asset_is_deleted(a))
            .map(|a| a.asset_id)
            .collect();
        ids.sort();
        ids
    }

    /// The stack id an asset's current sidecar membership register points at, if any.
    fn membership_stack_id(&self, asset: &AssetState) -> Option<Uuid> {
        asset
            .sidecar
            .stack_membership
            .get()
            .and_then(|m| m.as_ref())
            .map(|m| m.stack_id)
    }

    /// The **derived** cull state of a stack/group (owner: [Organization — Culling]): computed
    /// from its members' flags every time, never stored, so it cannot diverge from the
    /// per-asset flags. `None` when the stack has no (non-trashed) members.
    ///
    /// [Organization — Culling]: https://docs/design/organization/#culling
    pub fn group_cull_state(&self, stack_id: Uuid) -> Option<GroupCullState> {
        let flags = self
            .stack_members(stack_id)
            .into_iter()
            .map(|id| self.cull_flag(&id));
        GroupCullState::derive(flags)
    }

    /// Apply `flag` to every member of `stack_id` — the doc's "flagging a collapsed stack
    /// applies the flag to each member", one `metadata-update` per member, committed as one: a
    /// failure or a crash leaves every member as it was. Returns the members flagged (sorted).
    pub fn flag_stack(&mut self, stack_id: Uuid, flag: CullFlag) -> Result<Vec<Uuid>> {
        let members = self.stack_members(stack_id);
        let next = members
            .iter()
            .map(|id| {
                let stamp = self.next_stamp(id)?;
                self.next_state(id, Action::MetadataUpdate, None, |s, _| {
                    s.cull.set(flag, stamp);
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if !next.is_empty() {
            self.commit_states(next)?;
        }
        Ok(members)
    }

    /// The reject-**sweep**: batch-move every `Reject`-flagged, not-already-trashed managed
    /// asset to trash — a soft delete carrying the signed `retain_days` retention window, or each its
    /// album's for `None`. This is the *only* destructive step of culling and is reversible via
    /// [`restore`](Self::restore) until the retention window elapses. Returns the swept asset
    /// ids (sorted). Written in batches ([`sweep`](Self::sweep)), so a failure leaves whole ones.
    #[tracing::instrument(skip_all)]
    pub fn reject_sweep(&mut self, retain_days: impl Into<Option<i64>>) -> Result<Vec<Uuid>> {
        let retain_days = retain_days.into();
        let targets = self.assets_by_cull(CullFlag::Reject);
        self.sweep(&targets, retain_days, |_| {})?;
        tracing::info!(swept = targets.len(), "cull: reject sweep complete");
        Ok(targets)
    }

    // ── Image regions (owner: Organization — Labels) ────────────────────────────────────
    //
    // Regions live in the asset's signed sidecar, so every edit is a `metadata-update` like a
    // tag or a caption. Deleting a region is final: the region map merges as a semilattice in
    // which a tombstone absorbs every live write (`sidecar::region`).

    /// The live region `region_id` of `asset_id`, or [`LifecycleError::NotFound`].
    fn live_region_of(&self, asset_id: &Uuid, region_id: &Uuid) -> Result<Region> {
        self.assets
            .get(asset_id)
            .and_then(|a| a.sidecar.regions.get(region_id))
            .and_then(live_region)
            .cloned()
            .ok_or_else(|| LifecycleError::NotFound(format!("region {region_id} of {asset_id}")))
    }

    /// Mark a region of `asset_id` and return its new id (UUIDv7). The shape is in coordinates
    /// normalized to `[0, 1]` over the original's display orientation.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id))]
    pub fn add_region(&mut self, asset_id: &Uuid, shape: RegionShape) -> Result<Uuid> {
        shape.validate()?;
        let region_id = Uuid::now_v7();
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            let register = s.regions.entry(region_id).or_default();
            write_region(register, Some(Region::new(shape)), stamp);
        })?;
        tracing::info!(region_id = %region_id, "region added");
        Ok(region_id)
    }

    /// Delete a region. Final: a concurrent or later edit of it on another device does not
    /// bring it back once the two merge.
    #[tracing::instrument(skip(self), fields(asset_id = %asset_id, region_id = %region_id))]
    pub fn delete_region(&mut self, asset_id: &Uuid, region_id: &Uuid) -> Result<()> {
        self.live_region_of(asset_id, region_id)?;
        let region_id = *region_id;
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            let register = s.regions.entry(region_id).or_default();
            write_region(register, None, stamp);
        })
    }

    /// Add a label to a region.
    #[tracing::instrument(skip(self, label), fields(asset_id = %asset_id, region_id = %region_id))]
    pub fn add_region_label(
        &mut self,
        asset_id: &Uuid,
        region_id: &Uuid,
        label: &str,
    ) -> Result<()> {
        let label = normalize_label(label)?;
        let mut region = self.live_region_of(asset_id, region_id)?;
        let region_id = *region_id;
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, add_id| {
            region.labels.add(label, add_id);
            let register = s.regions.entry(region_id).or_default();
            write_region(register, Some(region), stamp);
        })
    }

    /// Remove a label from a region: every add of it this device has observed. Returns how
    /// many adds were removed; 0 writes nothing.
    #[tracing::instrument(skip(self, label), fields(asset_id = %asset_id, region_id = %region_id))]
    pub fn remove_region_label(
        &mut self,
        asset_id: &Uuid,
        region_id: &Uuid,
        label: &str,
    ) -> Result<usize> {
        let label = normalize_label(label)?;
        let mut region = self.live_region_of(asset_id, region_id)?;
        let removed = remove_label(&mut region.labels, &label);
        if removed == 0 {
            return Ok(0);
        }
        let region_id = *region_id;
        let stamp = self.next_stamp(asset_id)?;
        self.append_lifecycle(asset_id, Action::MetadataUpdate, None, move |s, _| {
            let register = s.regions.entry(region_id).or_default();
            write_region(register, Some(region), stamp);
        })?;
        Ok(removed)
    }

    /// The asset's live regions, by id. Empty for an unknown asset.
    pub fn regions(&self, asset_id: &Uuid) -> Vec<(Uuid, Region)> {
        self.assets.get(asset_id).map_or_default(|a| {
            a.sidecar
                .regions
                .iter()
                .filter_map(|(id, reg)| live_region(reg).map(|r| (*id, r.clone())))
                .collect()
        })
    }

    /// The container album of `stack_id`: the album its members share, else the one its label
    /// record names.
    fn stack_album(&self, stack_id: Uuid) -> Result<Uuid> {
        if let Some(album) = self
            .stack_members(stack_id)
            .first()
            .and_then(|id| self.assets.get(id))
            .map(|a| a.album_id)
        {
            return Ok(album);
        }
        match read_doc_file(&stack_doc_path(&self.root, &stack_id))? {
            Some(bytes) => {
                Ok(StackDocV1::from_canonical_slice(&bytes, STACK_DOC_SCHEMA_V1)?.album_id)
            }
            None => Err(LifecycleError::NotFound(format!("stack {stack_id}"))),
        }
    }

    /// `stack_id`'s label record: the persisted one, or an empty one in its container album.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] for a stack with no members and no record;
    /// [`LifecycleError::UnverifiedDocument`] when the persisted record does not verify.
    pub fn stack_doc(&self, stack_id: Uuid) -> Result<StackDocV1> {
        if let Some(doc) = self.kept_stack_doc(stack_id)? {
            return Ok(doc);
        }
        Ok(StackDocV1::new(stack_id, self.stack_album(stack_id)?))
    }

    /// The label record of `stack_id` that is on disk, or `None` when it has none.
    fn kept_stack_doc(&self, stack_id: Uuid) -> Result<Option<StackDocV1>> {
        let Some(bytes) = read_doc_file(&stack_doc_path(&self.root, &stack_id))? else {
            return Ok(None);
        };
        let mut doc = StackDocV1::from_canonical_slice(&bytes, STACK_DOC_SCHEMA_V1)?;
        if doc.stack_id != stack_id {
            return Err(LifecycleError::UnverifiedDocument(stack_id));
        }
        if !doc.verify(&self.directory) {
            let author = doc.signed_by;
            if !self.is_former_self(author.as_ref())
                || !doc.verify(&self.former_directory(author.as_ref()))
            {
                return Err(LifecycleError::UnverifiedDocument(stack_id));
            }
            tracing::debug!(%stack_id, "stack label record predates the account id; signed again");
            doc.sign(self.author(), self.device_signer.as_ref())?;
        }
        Ok(Some(doc))
    }

    fn store_stack_doc(&self, mut doc: StackDocV1) -> Result<()> {
        if !doc.verify(&self.directory) {
            doc.sign(self.author(), self.device_signer.as_ref())?;
        }
        let path = stack_doc_path(&self.root, &doc.stack_id);
        write_record(&path, &doc.to_canonical_vec(), doc.version_hash())?;
        tracing::debug!(
            stack_id = %doc.stack_id,
            labels = doc.labels.value().len(),
            "stack label record persisted"
        );
        self.follow_record(|asset| {
            let membership = asset.sidecar.stack_membership.get();
            membership
                .and_then(Option::as_ref)
                .is_some_and(|m| m.stack_id == doc.stack_id)
        });
        Ok(())
    }

    /// Add a label to a stack.
    #[tracing::instrument(skip(self, label), fields(stack_id = %stack_id))]
    pub fn add_stack_label(&mut self, stack_id: Uuid, label: &str) -> Result<()> {
        let label = normalize_label(label)?;
        let mut doc = self.stack_doc(stack_id)?;
        doc.revise()?;
        let add_id = self.issue_add_id_for(&doc.labels);
        doc.labels.add(label, add_id);
        self.store_stack_doc(doc)
    }

    /// Remove a label from a stack: every add of it this device has observed. Returns how many
    /// adds were removed; 0 writes nothing.
    #[tracing::instrument(skip(self, label), fields(stack_id = %stack_id))]
    pub fn remove_stack_label(&mut self, stack_id: Uuid, label: &str) -> Result<usize> {
        let label = normalize_label(label)?;
        let mut doc = self.stack_doc(stack_id)?;
        doc.revise()?;
        let removed = remove_label(&mut doc.labels, &label);
        if removed > 0 {
            self.store_stack_doc(doc)?;
        }
        Ok(removed)
    }

    /// The stack's current labels.
    pub fn stack_labels(&self, stack_id: Uuid) -> Result<BTreeSet<String>> {
        Ok(self.stack_doc(stack_id)?.labels.value())
    }

    /// What [`stack_labels`](Self::stack_labels) answers for each of `stacks`, going through the
    /// library once. One stack at a time, each without a record goes through all of it.
    #[must_use]
    pub fn labels_of_stacks(&self, stacks: &[Uuid]) -> Vec<Result<BTreeSet<String>>> {
        // A stack has a container album, and so an empty record, while it has a member.
        let live: HashSet<Uuid> = if stacks.is_empty() {
            HashSet::new()
        } else {
            let assets = self.assets.values();
            assets
                .filter(|asset| !asset_is_deleted(asset))
                .filter_map(|asset| self.membership_stack_id(asset))
                .collect()
        };
        let labels = |id: &Uuid| match self.kept_stack_doc(*id)? {
            Some(doc) => Ok(doc.labels.value()),
            None if live.contains(id) => Ok(BTreeSet::new()),
            None => Err(LifecycleError::NotFound(format!("stack {id}"))),
        };
        stacks.iter().map(labels).collect()
    }

    /// Seal the stack's record under its container album's current-epoch AMK.
    pub fn seal_stack_doc(&self, stack_id: Uuid) -> Result<Vec<u8>> {
        let doc = self.stack_doc(stack_id)?;
        let album = self.album(&doc.album_id)?;
        let amk = Amk::from_bytes(album.amks[&album.current_epoch]);
        Ok(doc.seal(&amk, AmkVersion(album.current_epoch))?)
    }

    /// Open a sealed stack record another device of this account sent, verify it under the device
    /// it names in this account's directory, and merge it into the local one. Every epoch of `album_id` this
    /// workspace holds is tried, newest first. A version this device verified before, and has since
    /// replaced, is refused as [`Merged::Stale`].
    ///
    /// # Errors
    ///
    /// [`LifecycleError::Document`] when no held AMK opens it, it does not decode, or it places
    /// the stack in another album than the local record; [`LifecycleError::UnverifiedDocument`]
    /// when it does not verify. Nothing is merged.
    #[tracing::instrument(skip(self, wire), fields(stack_id = %stack_id, album_id = %album_id))]
    pub fn apply_remote_stack_doc(
        &mut self,
        stack_id: Uuid,
        album_id: Uuid,
        wire: &[u8],
    ) -> Result<Merged> {
        let album = self.album(&album_id)?;
        let mut result = Err(LifecycleError::NotFound(format!("album {album_id} keys")));
        for amk in album.amks.values().rev() {
            result = StackDocV1::open_sealed(
                wire,
                &Amk::from_bytes(*amk),
                &stack_id,
                STACK_DOC_SCHEMA_V1,
            )
            .map_err(LifecycleError::from);
            if result.is_ok() {
                break;
            }
        }
        let remote = result?;
        if remote.album_id != album_id || !remote.verify(&self.directory) {
            tracing::warn!("remote stack label record does not verify; refused");
            return Err(LifecycleError::UnverifiedDocument(stack_id));
        }
        self.merge_stack_doc(&remote)
    }

    /// Merge an already-trusted stack record into the local one and persist the result.
    pub(super) fn merge_stack_doc(&mut self, remote: &StackDocV1) -> Result<Merged> {
        let path = stack_doc_path(&self.root, &remote.stack_id);
        let mut doc = match self.stack_doc(remote.stack_id) {
            Ok(doc) => doc,
            Err(LifecycleError::NotFound(_)) => StackDocV1::new(remote.stack_id, remote.album_id),
            Err(e) => return Err(e),
        };
        let merged = doc.merge(remote, &seen_versions(&path)?)?;
        if matches!(merged, Merged::Adopted | Merged::Combined) {
            self.store_stack_doc(doc)?;
        }
        remember_version(&path, remote.version_hash())?;
        tracing::info!(stack_id = %remote.stack_id, version = remote.version, ?merged, "stack label record merged");
        Ok(merged)
    }
}

#[cfg(test)]
mod tests;
