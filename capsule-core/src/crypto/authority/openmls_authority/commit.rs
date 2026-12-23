//! Making a commit. Every ceremony opens its epoch through [`stage`](OpenMlsAuthority::stage) and
//! [`merge_staged`](OpenMlsAuthority::merge_staged), so what a commit must carry (the album context
//! of the new epoch, and a hybrid signature for every leaf it brings) is attached in one place.

use std::collections::BTreeSet;

use openmls::group::MlsGroup;
use openmls::prelude::{KeyPackage, LeafNodeIndex, NewSignerBundle, Proposal, Sender};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::OpenMlsProvider as _;

use super::super::admission::AdmittedCreates;
use super::context::AlbumContext;
use super::identity::{self, MlsDeviceIdentity, VerifiedKeyPackage};
use super::messages::{LeafSignatures, SignedHandshake};
use super::provider::CapsuleMlsProvider;
use super::upgrade::TombstoneMark;
use super::{CommitAad, OpenMlsAuthority, OpenMlsAuthorityError, Result, Roles};
use crate::crypto::keys::{AmkVersion, HybridSigningKey};

/// What a commit does besides opening an epoch, which every commit does.
#[derive(Default)]
pub(super) struct CommitPlan {
    /// The devices it adds.
    pub adds: Vec<VerifiedKeyPackage>,
    /// The leaves it removes.
    pub removals: Vec<LeafNodeIndex>,
    /// The role map it puts in place, when it changes it.
    pub roles: Option<Roles>,
    /// Whether it commits the proposals this member holds. Any other commit leaves them out, so
    /// that a block is not undone by a proposal of the account it removes.
    pub proposals: bool,
    /// Whether this device's own leaf takes a new signature key too. A commit always gives it a new
    /// encryption key.
    pub fresh_signer: bool,
    /// Whether this device, the group's only member, goes on as another account and stays the owner.
    /// Nobody else is there to judge the commit, and no other commit may do this.
    pub rebind: bool,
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
    /// The album context the commit puts in place.
    context: AlbumContext,
    /// The signatures of the leaves the commit brings.
    leaves: LeafSignatures,
    /// The creates it closes the current epoch over. One recorded after this is late.
    creates: AdmittedCreates,
    /// The signature key this device's new leaf carries, when the commit replaces it.
    signer: Option<SignatureKeyPair>,
}

impl OpenMlsAuthority {
    /// Build and stage the commit `plan` describes, without merging it: mint the epoch's write
    /// key, attest its public half in the album context, give this device a fresh leaf, and sign
    /// that leaf with the device key. It is then judged as every other member will judge it. A
    /// failure leaves no commit pending.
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
        let creates = self.admissions.open().clone();
        let closing = creates.closing();
        let context = AlbumContext {
            owner: if plan.rebind {
                self.identity.user_id
            } else {
                self.context.owner
            },
            roles: plan.roles.unwrap_or_else(|| self.context.roles.clone()),
            amk_version: self.next_version()?,
            write_tier_pub: write_tier.verifying_key(),
            history: self.history_after(closing)?,
            ..self.context.clone()
        };
        let aad = CommitAad {
            closing,
            tombstone: plan.tombstone,
        };
        let aad = crate::cbor::to_canonical_vec(&aad)
            .map_err(|e| OpenMlsAuthorityError::Message(format!("commit aad encode: {e}")))?;
        let mut leaves = LeafSignatures::default();
        leaves.extend(plan.adds.iter().map(|add| add.leaf_sig.clone()));
        if plan.proposals {
            leaves.extend(self.proposed_leaves.clone().into_entries());
        }
        let adds: Vec<KeyPackage> = plan.adds.into_iter().map(|add| add.key_package).collect();

        let provider = &self.identity.provider;
        let signer = plan
            .fresh_signer
            .then(MlsDeviceIdentity::new_signer)
            .transpose()?;
        let builder = self
            .group
            .commit_builder()
            .with_aad(aad)
            .force_self_update(true)
            .consume_proposal_store(plan.proposals)
            .propose_adds(adds)
            .propose_removals(plan.removals)
            .propose_group_context_extensions(context.to_extensions()?)
            .map_err(|e| failed("propose context", &e))?
            .load_psks(provider.storage())
            .map_err(|e| failed("load psks", &e))?;
        let (rand, crypto, old) = (
            provider.rand(),
            provider.crypto(),
            &self.identity.mls_signer,
        );
        let built = match &signer {
            None => builder.build(rand, crypto, old, |_| true),
            Some(signer) => {
                let new = NewSignerBundle {
                    signer,
                    credential_with_key: self.identity.credential_for(signer)?,
                };
                builder.build_with_new_signer(rand, crypto, old, new, |_| true)
            }
        };
        let bundle = built
            .map_err(|e| failed("build", &e))?
            .stage_commit(provider)
            .map_err(|e| failed("stage", &e))?;

        // OpenMLS drew this leaf's keys while it built the commit, so it is signed only now.
        let staged = self
            .group
            .pending_commit()
            .ok_or_else(|| OpenMlsAuthorityError::Commit("no commit is pending".into()))?;
        if !plan.rebind {
            self.judge_commit(staged, self.group.own_leaf_index(), closing)?;
        }
        let own_leaf = staged.update_path_leaf_node().ok_or_else(|| {
            OpenMlsAuthorityError::Commit("the commit carries no leaf of its own".into())
        })?;
        // The leaves the commit takes out of the tree: those it removes, and those it replaces.
        let mut gone = BTreeSet::from([self.group.own_leaf_index().u32()]);
        for queued in staged.queued_proposals() {
            match (queued.proposal(), queued.sender()) {
                (Proposal::Remove(remove), _) => gone.insert(remove.removed().u32()),
                (Proposal::Update(_), Sender::Member(index)) => gone.insert(index.u32()),
                _ => false,
            };
        }
        leaves.extend([self.identity.sign_leaf(own_leaf)?]);

        let (commit, welcome, _group_info) = bundle.into_messages();
        let welcome = welcome
            .map(|welcome| {
                // A joiner verifies every leaf, so it gets every signature: those of the leaves
                // that stay, and those of the ones this commit brings.
                let staying = leaf_hashes(&self.group, |index| !gone.contains(&index.u32()))?;
                let mut all = self.leaf_sigs.of(&staying);
                all.extend(leaves.clone().into_entries());
                SignedHandshake::new(&welcome, all)
            })
            .transpose()?;
        let commit = SignedHandshake::new(&commit, leaves.clone())?;
        self.staged = Some(StagedEpoch {
            write_tier,
            context,
            leaves,
            creates,
            signer,
        });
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
        if let Some(signer) = staged.signer {
            self.identity.mls_signer = signer;
            self.identity.store_signer()?;
        }
        self.keep_leaf_signatures(staged.leaves)?;
        let me = self.identity.leaf_identity();
        self.admissions
            .close(self.ceiling, staged.creates.closing(), staged.creates);
        self.enter_epoch(staged.context, me, Some(staged.write_tier), true)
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
