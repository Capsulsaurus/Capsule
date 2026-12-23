//! Making a commit. Every ceremony opens its epoch through [`stage`](OpenMlsAuthority::stage) and
//! [`merge_staged`](OpenMlsAuthority::merge_staged), so what a commit must carry (the new epoch's
//! write key in its authenticated data, and a hybrid signature for every leaf it brings) is
//! attached in one place.

use std::collections::BTreeSet;

use openmls::group::MlsGroup;
use openmls::prelude::{KeyPackage, LeafNodeIndex};
use openmls_traits::OpenMlsProvider as _;

use super::identity::{self, VerifiedKeyPackage};
use super::messages::{LeafSignatures, SignedHandshake};
use super::provider::CapsuleMlsProvider;
use super::upgrade::TombstoneMark;
use super::{CommitAad, OpenMlsAuthority, OpenMlsAuthorityError, Result, WriteTierIngest};
use crate::crypto::keys::{AmkVersion, HybridSigningKey};

/// What a commit does besides opening an epoch, which every commit does.
#[derive(Default)]
pub(super) struct CommitPlan {
    /// The devices it adds.
    pub adds: Vec<VerifiedKeyPackage>,
    /// The leaves it removes.
    pub removals: Vec<LeafNodeIndex>,
    /// The freeze it declares, for the one tombstone commit of an upgrade.
    pub tombstone: Option<TombstoneMark>,
}

/// What a staged commit has to hand to others.
pub(super) struct CommitMessages {
    /// For the members the commit leaves in the group.
    pub commit: SignedHandshake,
    /// For the devices it adds, when it adds any.
    pub welcome: Option<SignedHandshake>,
}

/// What this member keeps of its own commit until the commit is merged or discarded. Never
/// persisted: a pending commit does not outlive a restart.
pub(super) struct StagedEpoch {
    /// The write key minted for the epoch.
    write_tier: HybridSigningKey,
    /// The signatures of the leaves the commit brings.
    leaves: LeafSignatures,
}

impl OpenMlsAuthority {
    /// Build and stage the commit `plan` describes, without merging it: mint the epoch's write
    /// key, attest its public half in the authenticated data, give this device a fresh leaf, and
    /// sign that leaf with the device key. A failure leaves no commit pending.
    pub(super) fn stage(&mut self, plan: CommitPlan) -> Result<CommitMessages> {
        if self.staged.is_some() {
            return Err(OpenMlsAuthorityError::Commit(
                "a commit of this device is already pending".into(),
            ));
        }
        let staged = self.try_stage(plan);
        if staged.is_err() {
            self.discard_staged()?;
        }
        staged
    }

    fn try_stage(&mut self, plan: CommitPlan) -> Result<CommitMessages> {
        let failed = |step: &str, e: &dyn std::fmt::Debug| {
            OpenMlsAuthorityError::Commit(format!("{step}: {e:?}"))
        };
        let write_tier = HybridSigningKey::generate();
        let attestation = self.next_write_tier_attestation(&write_tier)?;
        let aad = match plan.tombstone {
            Some(mark) => CommitAad::Tombstone {
                write_tier: attestation,
                mark,
            },
            None => CommitAad::WriteTier(attestation),
        };
        let aad = crate::cbor::to_canonical_vec(&aad)
            .map_err(|e| OpenMlsAuthorityError::Message(format!("commit aad encode: {e}")))?;
        let removals: BTreeSet<u32> = plan.removals.iter().map(LeafNodeIndex::u32).collect();
        let mut leaves = LeafSignatures::default();
        leaves.extend(plan.adds.iter().map(|add| add.leaf_sig.clone()));
        let adds: Vec<KeyPackage> = plan.adds.into_iter().map(|add| add.key_package).collect();

        let provider = &self.identity.provider;
        let bundle = self
            .group
            .commit_builder()
            .with_aad(aad)
            .force_self_update(true)
            .propose_adds(adds)
            .propose_removals(plan.removals)
            .load_psks(provider.storage())
            .map_err(|e| failed("load psks", &e))?
            .build(
                provider.rand(),
                provider.crypto(),
                &self.identity.mls_signer,
                |_| true,
            )
            .map_err(|e| failed("build", &e))?
            .stage_commit(provider)
            .map_err(|e| failed("stage", &e))?;

        // OpenMLS drew this leaf's keys while it built the commit, so it is signed only now.
        let own_leaf = self
            .group
            .pending_commit()
            .and_then(|commit| commit.update_path_leaf_node())
            .ok_or_else(|| {
                OpenMlsAuthorityError::Commit("the commit carries no leaf of its own".into())
            })?;
        leaves.extend([self.identity.sign_leaf(own_leaf)?]);

        let (commit, welcome, _group_info) = bundle.into_messages();
        let welcome = welcome
            .map(|welcome| {
                // A joiner verifies every leaf, so it gets every signature: those of the leaves
                // that stay, and those of the ones this commit brings.
                let own = self.group.own_leaf_index();
                let staying = leaf_hashes(&self.group, |index| {
                    index != own && !removals.contains(&index.u32())
                })?;
                let mut all = self.leaf_sigs.of(&staying);
                all.extend(leaves.clone().into_entries());
                SignedHandshake::new(&welcome, all)
            })
            .transpose()?;
        let commit = SignedHandshake::new(&commit, leaves.clone())?;
        self.staged = Some(StagedEpoch { write_tier, leaves });
        Ok(CommitMessages { commit, welcome })
    }

    /// Merge the commit [`stage`](Self::stage) left pending: advance the epoch, hold its AMK and
    /// the write key minted for it, and keep the signatures of the leaves now in the tree.
    pub(super) fn merge_staged(&mut self) -> Result<AmkVersion> {
        let staged = self
            .staged
            .take()
            .ok_or_else(|| OpenMlsAuthorityError::Commit("no staged commit to merge".into()))?;
        self.group
            .merge_pending_commit(&self.identity.provider)
            .map_err(|e| OpenMlsAuthorityError::Commit(format!("merge: {e:?}")))?;
        self.keep_leaf_signatures(staged.leaves)?;
        self.ingest_current_epoch(WriteTierIngest::Minted(staged.write_tier), true)
    }

    /// Drop this member's own pending commit, and the keys minted for an epoch that will not be.
    pub(super) fn discard_staged(&mut self) -> Result<()> {
        self.staged = None;
        self.group
            .clear_pending_commit(
                <CapsuleMlsProvider as openmls_traits::OpenMlsProvider>::storage(
                    &self.identity.provider,
                ),
            )
            .map_err(|e| OpenMlsAuthorityError::Commit(format!("clear pending: {e:?}")))
    }

    /// Take the signatures of leaves a merged commit brought, and let go of those whose leaf the
    /// tree no longer holds.
    pub(super) fn keep_leaf_signatures(&mut self, brought: LeafSignatures) -> Result<()> {
        self.leaf_sigs.extend(brought.into_entries());
        let present = leaf_hashes(&self.group, |_| true)?;
        self.leaf_sigs = self.leaf_sigs.of(&present);
        Ok(())
    }
}

/// The hashes of the leaves of `group` whose index `keep` accepts.
fn leaf_hashes(
    group: &MlsGroup,
    keep: impl Fn(LeafNodeIndex) -> bool,
) -> Result<BTreeSet<crate::crypto::hash::Hash32>> {
    group
        .treesync()
        .full_leaves()
        .filter(|(index, _)| keep(*index))
        .map(|(_, leaf)| identity::leaf_hash(leaf))
        .collect()
}
