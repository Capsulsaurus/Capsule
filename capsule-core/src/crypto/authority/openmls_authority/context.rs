//! What every member of an album group agrees on besides its tree: the album context, a
//! group-context extension that each commit writes again. It says who owns the album, who may read
//! and who may write, and it attests the write-tier key of the epoch it belongs to. A member judges
//! a commit by the context it already holds, and never by the server's roster.

use std::collections::BTreeMap;

use openmls::extensions::{
    Extension, ExtensionType, Extensions, RequiredCapabilitiesExtension, UnknownExtension,
};
use openmls::group::GroupContext;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::history::HistoryHeads;
use super::identity::LeafIdentity;
use super::messages::HistoryPolicy;
use super::{OpenMlsAuthorityError, Result};
use crate::crypto::keys::HybridVerifyingKey;
use crate::crypto::membership::MemberRole;

/// The codepoint of the album context, from RFC 9420's private-use range.
pub(super) const ALBUM_CONTEXT: ExtensionType = ExtensionType::Unknown(ALBUM_CONTEXT_ID);
const ALBUM_CONTEXT_ID: u16 = 0xF0CA;

/// The album context of one epoch. It is under the group's key schedule, so members who disagree
/// on it share no key, and a joiner finds it in the GroupInfo of its Welcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AlbumContext {
    /// The account that owns the album. Every device of it has full authority.
    pub owner: Uuid,
    /// Every other account of the album, and what it may do.
    pub roles: BTreeMap<Uuid, MemberRole>,
    /// How much history a joiner may read, fixed when the album is founded.
    pub history_policy: HistoryPolicy,
    /// The epoch this context belongs to.
    pub amk_version: u32,
    /// The public half of that epoch's write-tier key.
    pub write_tier_pub: HybridVerifyingKey,
    /// The commitment to every earlier epoch: its keys, and what it admitted.
    pub history: HistoryHeads,
}

impl AlbumContext {
    /// The extensions of the group context: this one, and the requirement that every leaf knows it.
    pub(super) fn to_extensions(&self) -> Result<Extensions<GroupContext>> {
        let bytes = crate::cbor::to_canonical_vec(self)
            .map_err(|e| OpenMlsAuthorityError::Context(format!("encode: {e}")))?;
        Extensions::from_vec(vec![
            Extension::RequiredCapabilities(RequiredCapabilitiesExtension::new(
                &[ALBUM_CONTEXT],
                &[],
                &[],
            )),
            Extension::Unknown(ALBUM_CONTEXT_ID, UnknownExtension(bytes)),
        ])
        .map_err(|e| OpenMlsAuthorityError::Context(format!("extensions: {e:?}")))
    }

    /// The album context in `extensions`, which must hold it and nothing else but the requirement
    /// [`to_extensions`](Self::to_extensions) writes.
    pub(super) fn of(extensions: &Extensions<GroupContext>) -> Result<Self> {
        let UnknownExtension(bytes) = extensions
            .unknown(ALBUM_CONTEXT_ID)
            .ok_or_else(|| OpenMlsAuthorityError::Context("the group has none".into()))?;
        let context: Self = crate::cbor::from_slice(bytes)
            .map_err(|e| OpenMlsAuthorityError::Context(format!("decode: {e}")))?;
        if context.to_extensions()? != *extensions {
            return Err(OpenMlsAuthorityError::Context(
                "the group context holds something else".into(),
            ));
        }
        Ok(context)
    }

    /// Whether the account belongs to the album.
    pub(super) fn is_member(&self, user: Uuid) -> bool {
        self.owner == user || self.roles.contains_key(&user)
    }

    /// Whether the account may write, and so may open an epoch.
    pub(super) fn can_write(&self, user: Uuid) -> bool {
        self.owner == user || self.roles.get(&user) == Some(&MemberRole::Writer)
    }

    /// Judge one change by who asked for it. The owner may add and remove anyone. Everybody else,
    /// a reader too, changes only the leaves of their own account.
    pub(super) fn judge_change(&self, change: &Change) -> Result<()> {
        let author = change.author.user_id;
        let refused = |why: &str| {
            Err(OpenMlsAuthorityError::NotEntitled(format!(
                "account {author} {why}"
            )))
        };
        if !self.is_member(author) {
            return refused("is not of this album");
        }
        match change.kind {
            ChangeKind::Add(user) | ChangeKind::Remove(user)
                if author != self.owner && author != user =>
            {
                refused(&format!("changes the devices of account {user}"))
            }
            ChangeKind::Update(device) if device != change.author => {
                refused("gives its leaf to another device")
            }
            _ => Ok(()),
        }
    }

    /// Judge the context `next` that a commit by `committer` puts in the place of this one.
    /// `members` are the accounts that have a leaf once the commit is merged.
    pub(super) fn judge_successor(
        &self,
        next: &Self,
        committer: LeafIdentity,
        members: impl IntoIterator<Item = Uuid>,
    ) -> Result<()> {
        let refused = |why: String| Err(OpenMlsAuthorityError::NotEntitled(why));
        let author = committer.user_id;
        if !self.can_write(author) {
            return refused(format!(
                "account {author} may not write, so it may not commit"
            ));
        }
        if next.owner != self.owner || next.history_policy != self.history_policy {
            return refused("the owner and the history policy of an album are fixed".into());
        }
        if next.roles != self.roles && author != self.owner {
            return refused(format!(
                "account {author} changes a role and is not the owner"
            ));
        }
        if next.write_tier_pub == self.write_tier_pub {
            return refused("the epoch keeps the write key of the one before".into());
        }
        if let Some(user) = members.into_iter().find(|user| !next.is_member(*user)) {
            return refused(format!("account {user} would have a leaf and no role"));
        }
        Ok(())
    }
}

/// One change to the tree and the member who asked for it: the committer, or for a proposal
/// committed by reference its sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub author: LeafIdentity,
    pub kind: ChangeKind,
}

/// What a [`Change`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChangeKind {
    /// Adds a device of this account.
    Add(Uuid),
    /// Removes a device of this account.
    Remove(Uuid),
    /// Replaces the author's leaf by one that names this device.
    Update(LeafIdentity),
}

#[cfg(test)]
mod tests;
