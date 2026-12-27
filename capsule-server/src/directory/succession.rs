//! Whether a directory may follow the one in force (SSoT: [Cryptography — Keys § Identity
//! Rotation]).
//!
//! A document under the account's identity key is not enough once the account has a recovery key:
//! a thief with a copied device holds the identity key too. So the recovery key a directory names
//! is one the server knows, a directory never drops it, and a new identity key takes the old one's
//! place only over the recovery key's signature.
//!
//! [Cryptography — Keys § Identity Rotation]: https://docs/design/cryptography/keys/#identity-rotation

use capsule_core::crypto::keys::{DeviceDirectory, HybridVerifyingKey};
use capsule_core::crypto::recovery_key::{RecoveryAnchor, follow};

use super::{PublishedDirectory, Succession};

/// How far ahead of the version in force a directory may be.
///
/// Every change of an account's devices is one version, so a device that was offline for long, or
/// a server restored from an old backup, is behind by a few. Whoever holds the identity key could
/// otherwise publish the highest number there is, after which the account can change no device any
/// more, not even to revoke that one.
pub const MAX_VERSION_JUMP: u64 = 1 << 16;

/// The highest version a first directory may have, as
/// [`MAX_FIRST_GENERATION`](capsule_core::crypto::escrow_write::MAX_FIRST_GENERATION) is for a
/// first escrow.
///
/// A server that lost the account takes its directory back at the version it had, which is far
/// above [`MAX_VERSION_JUMP`] once anybody made a full jump. The versions left above this are still
/// more than the owner can use.
pub const MAX_FIRST_VERSION: u64 = 1 << 32;

/// Why a directory may not follow the one in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotASuccessor {
    /// It names a recovery key that is neither the one in force nor the one it named before, or
    /// names none where it did before.
    #[error("the directory does not carry the account's recovery key")]
    Recovery,
    /// It is under another identity key, and the recovery key in force signed no rotation to it.
    #[error("the directory is under another identity key than the account's")]
    Identity,
    /// Its version is more than [`MAX_VERSION_JUMP`] ahead of the one in force, or above
    /// [`MAX_FIRST_VERSION`] where there is none.
    #[error("the directory's version is too far ahead of the version {stored} in force")]
    TooFarAhead {
        /// The version in force, 0 for none.
        stored: u64,
    },
}

/// Judge `next`, which verifies under `identity_key`, against the directory in force and the
/// recovery key `in_force`. `None` stands for a first directory.
///
/// # Errors
///
/// [`NotASuccessor`].
pub fn judge(
    stored: Option<&PublishedDirectory>,
    in_force: Option<&RecoveryAnchor>,
    next: &DeviceDirectory,
    identity_key: &[u8],
) -> Result<Option<Succession>, NotASuccessor> {
    let (version, bound) = stored.map_or((0, MAX_FIRST_VERSION), |stored| {
        (stored.directory_version, MAX_VERSION_JUMP)
    });
    if next.core.directory_version.saturating_sub(version) > bound {
        return Err(NotASuccessor::TooFarAhead { stored: version });
    }
    let named = next.core.recovery.as_ref().map(|recovery| &recovery.anchor);
    let before = stored.and_then(|stored| {
        capsule_core::cbor::from_slice::<DeviceDirectory>(&stored.document).ok()
    });
    let named_before = before
        .as_ref()
        .and_then(|before| before.core.recovery.as_ref())
        .map(|recovery| &recovery.anchor);
    // A first directory over no escrow may name its key: the account is new to this server and not to
    // its owner, as after the server lost everything, and the escrow that proves the key can only be
    // restored once a directory names it. Under the account's identity key either could be stored.
    let brings_its_key = stored.is_none() && in_force.is_none();
    // A device that has not heard of a new recovery key yet still publishes the one it knows.
    if !brings_its_key && named != named_before && (named.is_none() || named != in_force) {
        return Err(NotASuccessor::Recovery);
    }
    let Some(stored) = stored else {
        return Ok(None);
    };
    let rotated = stored.identity_key != identity_key;
    if rotated {
        // The key in force must be the one the directory in force names: a reader follows the
        // rotation from there, and could not from a key it never saw.
        let anchor = in_force
            .filter(|anchor| named_before == Some(*anchor) && named == Some(*anchor))
            .ok_or(NotASuccessor::Identity)?;
        let old = HybridVerifyingKey::from_bytes(&stored.identity_key)
            .map_err(|_| NotASuccessor::Identity)?;
        follow(&old, Some(&anchor.key), next)
            .filter(|followed| followed.identity.to_bytes() == identity_key)
            .ok_or(NotASuccessor::Identity)?;
    }
    Ok(Some(Succession {
        version: stored.directory_version,
        rotated_from: rotated.then(|| stored.identity_key.clone()),
    }))
}

#[cfg(test)]
mod tests;
