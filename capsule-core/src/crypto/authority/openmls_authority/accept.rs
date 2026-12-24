//! Taking a message from another member. A commit is judged whole while it is still staged: what
//! it does and who made it, the context it puts in place, the leaves it brings and, for the freeze
//! of an upgrade, the state it froze. Only then is it merged. A refusal leaves the group as it was,
//! so a message refused for something the caller can fetch may be presented again.

use openmls::group::{MlsGroup, StagedCommit};
use openmls::prelude::{
    LeafNodeIndex, ProcessedMessage, ProcessedMessageContent, Proposal, ProposalOrRefType, Sender,
};
use openmls_traits::OpenMlsProvider as _;

use super::super::admission::EpochClosing;
use super::context::{AlbumContext, Change, ChangeKind};
use super::identity::{self, LeafIdentity};
use super::messages::{LeafSignatures, SignedHandshake};
use super::upgrade::{AlbumStateSummary, TombstoneMark};
use super::{
    CommitAad, OpenMlsAuthority, OpenMlsAuthorityError, Result, describe_content, protocol_message,
};
use crate::crypto::keys::{AmkVersion, VerifiedDirectories};

/// Which of the two kinds of commit the caller expects.
#[derive(Clone, Copy)]
pub(super) enum Expected<'a> {
    /// Any commit but the freeze of an upgrade.
    Ordinary,
    /// The freeze of an upgrade, to be checked against this member's own state.
    Tombstone(&'a AlbumStateSummary),
}

/// What an accepted commit did.
pub(super) enum Accepted {
    /// It opened this epoch.
    Epoch(AmkVersion, Option<TombstoneMark>),
    /// It removed this device from the group.
    Evicted,
}

impl OpenMlsAuthority {
    /// Run `step`, and on a refusal put the group back as it was. Processing a message spends the
    /// key that opened it, so without this a message could be presented only once.
    pub(super) fn atomically<T>(&mut self, step: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = self.identity.provider.snapshot()?;
        let done = step(self);
        if let Err(refusal) = &done {
            tracing::debug!(album_id = %self.album_id, epoch = self.ceiling, error = %refusal, "message refused; the group is put back");
            self.identity.provider.restore(before)?;
            self.group = MlsGroup::load(self.identity.provider.storage(), self.group.group_id())
                .map_err(|e| OpenMlsAuthorityError::Persist(format!("group load: {e:?}")))?
                .ok_or_else(|| {
                    OpenMlsAuthorityError::Persist("group not found in storage".into())
                })?;
        }
        done
    }

    /// Open a protocol message another member sent.
    pub(super) fn open_message(
        &mut self,
        message: openmls::prelude::MlsMessageIn,
    ) -> Result<ProcessedMessage> {
        self.group
            .process_message(&self.identity.provider, protocol_message(message)?)
            .map_err(|e| OpenMlsAuthorityError::ProcessMessage(format!("{e:?}")))
    }

    /// The device behind a message's sender. A message from outside the group has none.
    pub(super) fn sender_of(&self, sender: &Sender) -> Result<(LeafNodeIndex, LeafIdentity)> {
        match sender {
            Sender::Member(index) => Ok((*index, self.device_at(*index)?)),
            _ => Err(OpenMlsAuthorityError::NotEntitled(
                "the sender is not a member".into(),
            )),
        }
    }

    /// The device whose leaf is at `index`. Every leaf was verified on its way in.
    pub(super) fn device_at(&self, index: LeafNodeIndex) -> Result<LeafIdentity> {
        let member = self.group.member(index).ok_or_else(|| {
            OpenMlsAuthorityError::NotEntitled(format!("no member at leaf {}", index.u32()))
        })?;
        LeafIdentity::of(member)
    }

    /// Judge a peer's commit and merge it, or refuse it with nothing changed.
    pub(super) fn accept_commit(
        &mut self,
        handshake: &SignedHandshake,
        directories: &VerifiedDirectories,
        expected: Expected<'_>,
    ) -> Result<Accepted> {
        self.atomically(|group| group.judge_and_merge(handshake, directories, expected))
    }

    fn judge_and_merge(
        &mut self,
        handshake: &SignedHandshake,
        directories: &VerifiedDirectories,
        expected: Expected<'_>,
    ) -> Result<Accepted> {
        let processed = self.open_message(handshake.message()?)?;
        let (committer, device) = self.sender_of(&processed.sender().clone())?;
        let aad = CommitAad::parse(processed.aad());
        let staged = match processed.into_content() {
            ProcessedMessageContent::StagedCommitMessage(staged) => *staged,
            other => {
                return Err(OpenMlsAuthorityError::UnexpectedMessage(format!(
                    "expected a commit, got {}",
                    describe_content(&other)
                )));
            }
        };
        let aad = aad?;
        let context = self.judge_commit(&staged, committer, aad.closing)?;
        self.judge_tombstone(&staged, device, aad.tombstone.as_ref(), expected)?;
        self.verify_new_leaves(&staged, &handshake.leaves, directories)?;

        let evicted = staged.self_removed();
        self.group
            .merge_staged_commit(&self.identity.provider, staged)
            .map_err(|e| OpenMlsAuthorityError::ProcessMessage(format!("merge: {e:?}")))?;
        if evicted {
            self.discard_staged()?;
            tracing::info!(album_id = %self.album_id, by = %device.device_id, "OpenMLS: evicted by processed commit");
            return Ok(Accepted::Evicted);
        }
        let seen = self.admissions.open().clone();
        self.admissions.close(self.ceiling, aad.closing, seen);
        let version = self.enter_epoch(context, device, None, false)?;
        self.keep_leaf_signatures(handshake.leaves.clone())?;
        // A commit of this device's own was staged against the epoch that just ended.
        self.discard_staged()?;
        tracing::debug!(album_id = %self.album_id, epoch = version.0, by = %device.device_id, "OpenMLS peer commit merged (AMK + write-tier private pending)");
        Ok(Accepted::Epoch(version, aad.tombstone))
    }

    /// Judge what a staged commit does, against the context in force. It is asked of this device's
    /// own commits too, so one the others would refuse never leaves. `closing` is what the commit
    /// says the current epoch admitted. Returns the context the commit
    /// puts in place.
    pub(super) fn judge_commit(
        &self,
        staged: &StagedCommit,
        committer: LeafNodeIndex,
        closing: EpochClosing,
    ) -> Result<AlbumContext> {
        let device = self.device_at(committer)?;
        let mut members: Vec<(LeafNodeIndex, LeafIdentity)> = self
            .group
            .members()
            .map(|member| Ok((member.index, LeafIdentity::of(&member.credential)?)))
            .collect::<Result<_>>()?;
        for queued in staged.queued_proposals() {
            if let Proposal::GroupContextExtensions(_) = queued.proposal() {
                // Its content is judged below. By reference it would be another member's.
                if queued.proposal_or_ref_type() != ProposalOrRefType::Proposal {
                    return Err(OpenMlsAuthorityError::NotEntitled(
                        "the group context is another member's proposal".into(),
                    ));
                }
                continue;
            }
            let change = self.change_of(queued.proposal(), queued.sender())?;
            self.context.judge_change(&change)?;
            match queued.proposal() {
                Proposal::Add(add) => members.push((
                    committer,
                    LeafIdentity::of(add.key_package().leaf_node().credential())?,
                )),
                Proposal::Remove(remove) => {
                    members.retain(|(index, _)| *index != remove.removed());
                }
                _ => {}
            }
        }
        if let Some(leaf) = staged.update_path_leaf_node() {
            self.context.judge_change(&Change {
                author: device,
                kind: ChangeKind::Update(LeafIdentity::of(leaf.credential())?),
            })?;
        }
        let next = AlbumContext::of(staged.group_context().extensions())?;
        self.context.judge_successor(
            &next,
            device,
            members.into_iter().map(|(_, member)| member.user_id),
        )?;
        let opened = self.next_version()?;
        if next.amk_version != opened {
            return Err(OpenMlsAuthorityError::Context(format!(
                "the commit attests epoch {}, but opens {opened}",
                next.amk_version
            )));
        }
        if next.history != self.history_after(closing)? {
            return Err(OpenMlsAuthorityError::Context(
                "the commit does not carry on the album's history".into(),
            ));
        }
        Ok(next)
    }

    /// One proposal as a change to the tree. A kind Capsule never sends is refused.
    fn change_of(&self, proposal: &Proposal, sender: &Sender) -> Result<Change> {
        let (_, author) = self.sender_of(sender)?;
        let kind = match proposal {
            Proposal::Add(add) => ChangeKind::Add(
                LeafIdentity::of(add.key_package().leaf_node().credential())?.user_id,
            ),
            Proposal::Remove(remove) => {
                ChangeKind::Remove(self.device_at(remove.removed())?.user_id)
            }
            Proposal::Update(update) => {
                ChangeKind::Update(LeafIdentity::of(update.leaf_node().credential())?)
            }
            other => {
                return Err(OpenMlsAuthorityError::NotEntitled(format!(
                    "a proposal of kind {:?}",
                    other.proposal_type()
                )));
            }
        };
        Ok(Change { author, kind })
    }

    /// Judge the freeze of an upgrade: only the owner freezes an album, the commit does nothing
    /// else, and this member's own state is what it froze.
    fn judge_tombstone(
        &self,
        staged: &StagedCommit,
        committer: LeafIdentity,
        mark: Option<&TombstoneMark>,
        expected: Expected<'_>,
    ) -> Result<()> {
        let (mark, summary) = match (mark, expected) {
            (None, Expected::Ordinary) => return Ok(()),
            (Some(mark), Expected::Tombstone(summary)) => (mark, summary),
            (Some(_), Expected::Ordinary) => {
                return Err(OpenMlsAuthorityError::Upgrade(
                    "AlbumTombstone commit must be processed via process_tombstone".into(),
                ));
            }
            (None, Expected::Tombstone(_)) => {
                return Err(OpenMlsAuthorityError::Upgrade(
                    "expected an AlbumTombstone commit, got an ordinary commit".into(),
                ));
            }
        };
        if committer.user_id != self.context.owner {
            return Err(OpenMlsAuthorityError::NotEntitled(format!(
                "account {} freezes the album and is not its owner",
                committer.user_id
            )));
        }
        if staged
            .queued_proposals()
            .any(|p| !matches!(p.proposal(), Proposal::GroupContextExtensions(_)))
        {
            return Err(OpenMlsAuthorityError::Upgrade(
                "an AlbumTombstone commit changes the members".into(),
            ));
        }
        if self.frozen_state_hash(summary)? != mark.frozen_state_hash {
            tracing::warn!(album_id = %self.album_id, intent_id = %mark.intent_id, "tombstone frozen-state hash mismatch; aborting upgrade");
            return Err(OpenMlsAuthorityError::FrozenStateMismatch);
        }
        Ok(())
    }

    /// Verify every leaf `staged` would bring into the group: an added device's, one an update
    /// proposal replaces, and the committer's own new one. The leaves already in the tree were
    /// verified by the commit or the Welcome that brought them.
    fn verify_new_leaves(
        &self,
        staged: &StagedCommit,
        signatures: &LeafSignatures,
        directories: &VerifiedDirectories,
    ) -> Result<()> {
        let brought = staged
            .queued_proposals()
            .filter_map(|queued| proposed_leaf(queued.proposal()));
        for leaf in brought.chain(staged.update_path_leaf_node()) {
            let who =
                identity::verify_leaf(leaf, signatures, directories).inspect_err(|error| {
                    tracing::warn!(album_id = %self.album_id, epoch = self.ceiling, %error, "commit refused: a leaf it brings does not verify");
                })?;
            tracing::debug!(album_id = %self.album_id, user_id = %who.user_id, device_id = %who.device_id, "commit: new leaf verified");
        }
        Ok(())
    }

    /// Take a member's proposal to change its own account's devices, and keep it for the commit of
    /// a member who may write. Every member needs it, since that commit names it and does not
    /// repeat it.
    pub fn receive_proposal(
        &mut self,
        proposal: &SignedHandshake,
        directories: &VerifiedDirectories,
    ) -> Result<()> {
        self.atomically(|group| {
            let processed = group.open_message(proposal.message()?)?;
            let queued = match processed.into_content() {
                ProcessedMessageContent::ProposalMessage(queued) => *queued,
                other => {
                    return Err(OpenMlsAuthorityError::UnexpectedMessage(format!(
                        "expected a proposal, got {}",
                        describe_content(&other)
                    )));
                }
            };
            let change = group.change_of(queued.proposal(), queued.sender())?;
            group.context.judge_change(&change)?;
            if let Some(leaf) = proposed_leaf(queued.proposal()) {
                identity::verify_leaf(leaf, &proposal.leaves, directories)?;
            }
            group
                .group
                .store_pending_proposal(group.identity.provider.storage(), queued)
                .map_err(|e| OpenMlsAuthorityError::Persist(format!("keep proposal: {e:?}")))?;
            group
                .proposed_leaves
                .extend(proposal.leaves.clone().into_entries());
            tracing::debug!(album_id = %group.album_id, author = %change.author.device_id, change = ?change.kind, "proposal kept for a writer's commit");
            Ok(())
        })
    }
}

/// The leaf a proposal brings, when it brings one.
pub(super) fn proposed_leaf(proposal: &Proposal) -> Option<&openmls::prelude::LeafNode> {
    match proposal {
        Proposal::Add(add) => Some(add.key_package().leaf_node()),
        Proposal::Update(update) => Some(update.leaf_node()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
