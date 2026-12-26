//! Who may store what in an account's escrow slots (SSoT: [Backup — Master-Key Escrow]).
//!
//! A session is not enough: a stolen one could then destroy the account's recovery path. The
//! server cannot open the blobs, but it holds the public keys their owner signs with. A new
//! recovery secret is accepted at once only from whoever knows the old one. The identity key
//! alone, which every device and therefore a thief of one holds, starts a change that waits, so
//! the owner sees it and can stop it.
//!
//! [Backup — Master-Key Escrow]: https://docs/design/backup-recovery/#master-key-escrow

use capsule_core::crypto::escrow_write::{
    MAX_FIRST_GENERATION, RootAuthority, RootEscrow, follows,
};
use capsule_core::crypto::keys::HybridVerifyingKey;
use capsule_core::crypto::recovery_key::RecoveryAnchor;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{RootRecord, RootSlot};

/// How long a change the identity key alone signed waits before it takes effect.
pub const ESCROW_LOCK: SignedDuration = SignedDuration::from_hours(7 * 24);

/// Why a store of the root slot was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RootReject {
    /// The slot is at `at`, and the statement does not name the generation after it.
    #[error("the escrow is at generation {at}")]
    Conflict {
        /// The generation in force.
        at: u64,
    },
    /// The identity key signed it, nothing signed is in force, and the directory names another
    /// recovery key: an escrow from before the key was replaced, or a new secret for a lost slot.
    #[error("the account's directory names another recovery key")]
    NotNamed,
    /// The statement is missing, or is not signed by the keys it needs.
    #[error("the store is not signed by the account's keys")]
    Unproven,
}

/// The recovery key an escrow in force names, or `None` for one stored before stores were signed.
#[must_use]
pub fn anchor_of(record: &RootRecord) -> Option<RecoveryAnchor> {
    RootEscrow::from_bytes(&record.escrow)
        .ok()?
        .write
        .map(|write| write.recovery)
}

/// Judge a store of `escrow` for `user` over the settled `slot`, where `identity` is the key the
/// account's published directory verifies under and `named` the recovery key it
/// names. `Ok` holds the instant the store takes effect, `None` meaning at once.
///
/// Beside the next generation, a copy of a lost escrow is taken: one the recovery key the
/// directory names signed, above what the slot holds. A slot that already names that key can so be
/// brought forward from an older copy to a newer one and never back. A slot that names another key
/// takes no copy, because its owner replaced the secret the copy opens with.
///
/// Where nothing signed is in force, the identity key alone fills the slot at once, but only for an
/// account whose directory names no other recovery key. Every escrow the account ever had carries
/// such a signature or may, so without this a session with an old copy and no key could fill a slot
/// the server lost and keep the owner's own copy out.
///
/// # Errors
///
/// [`RootReject`], the generation first: a client that is behind learns that before anything else.
pub fn judge_root(
    escrow: &RootEscrow,
    user: Uuid,
    slot: Option<&RootSlot>,
    identity: Option<&HybridVerifyingKey>,
    named: Option<&RecoveryAnchor>,
    now: Timestamp,
) -> Result<Option<Timestamp>, RootReject> {
    let write = escrow.write.as_ref().ok_or(RootReject::Unproven)?;
    let at = slot.map_or(0, |slot| slot.current.generation);
    let in_force = slot.and_then(|slot| anchor_of(&slot.current));
    let same_key = in_force.as_ref().is_none_or(|held| held == &write.recovery);
    if same_key
        && write.generation > at
        && write.generation <= MAX_FIRST_GENERATION
        && named == Some(&write.recovery)
        && escrow.confirmed(user)
    {
        tracing::info!(%user, at, generation = write.generation, "an escrow the account's recovery key signed is stored");
        return Ok(None);
    }
    if !follows(at, write.generation) {
        return Err(RootReject::Conflict { at });
    }
    let authorizer = match write.authority {
        RootAuthority::Recovery => in_force.as_ref().map(|anchor| &anchor.key),
        RootAuthority::Identity => identity,
    };
    if !authorizer.is_some_and(|key| escrow.verify(user, key)) {
        return Err(RootReject::Unproven);
    }
    let names_another = named.is_some_and(|named| named != &write.recovery);
    if in_force.is_none() && names_another {
        return Err(RootReject::NotNamed);
    }
    Ok(match (write.authority, in_force) {
        (RootAuthority::Identity, Some(_)) => Some(now + ESCROW_LOCK),
        // Nobody is known to hold a secret that a wait would protect.
        (RootAuthority::Identity, None) | (RootAuthority::Recovery, _) => None,
    })
}

#[cfg(test)]
mod tests;
