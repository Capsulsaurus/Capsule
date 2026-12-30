//! Which member of a stack stands for it: the one that the timeline, the lists and the search show.
//!
//! It is read from the signed registers and from what is in the trash, and never written. So a member
//! that is trashed, purged or moved to another album leaves nobody behind who is shown nowhere, a
//! restore gives the first one its place back, and two devices agree without another record.

use std::path::Path;

use capsule_core::import::group::stands_at;
use capsule_core::sidecar::SidecarV1;
use capsule_core::sidecar::sidecar_v1::StackRole;
use uuid::Uuid;

/// A member of a stack, by what decides its place.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Member<'a> {
    pub(crate) sidecar: &'a SidecarV1,
    pub(crate) in_trash: bool,
}

/// The member that stands for the others: of those outside the trash, or of all where none is, the
/// primary. Where there is none or more than one, the first by the order in which an import takes
/// files that are one photograph ([`stands_at`]).
pub(crate) fn stands_for<'a>(members: impl Iterator<Item = Member<'a>>) -> Option<Uuid> {
    let place = |member: &Member<'a>| {
        let stack = member.sidecar.stack_membership.get()?.as_ref()?;
        let role = match stack.role {
            StackRole::Primary => 0,
            StackRole::Member => 1,
            StackRole::Proxy => 2,
        };
        let name = member.sidecar.original_filename.as_deref();
        Some((
            member.in_trash,
            role,
            stands_at(Path::new(name.unwrap_or_default())),
            stack.member_index.unwrap_or(u32::MAX),
            member.sidecar.uuid,
        ))
    };
    members
        .filter_map(|member| place(&member))
        .min()
        .map(|place| place.4)
}

#[cfg(test)]
mod tests;
