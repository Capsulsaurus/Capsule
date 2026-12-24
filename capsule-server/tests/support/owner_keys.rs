//! An account's owner, as the server sees one: the identity key, one device and the recovery
//! secret that together sign what the recovery surface stores.

use capsule_core::crypto::escrow_write::{AlbumEscrow, RootAuthority, RootBlobs, RootEscrow};
use capsule_core::crypto::keys::{
    Author, DeviceDirectory, DeviceEntry, DirectoryCore, HybridSigningKey,
};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::recovery_key::{
    ChangedKey, DirectoryRecovery, KeyChange, RecoveryAnchor,
};
use capsule_server::directory::{DeviceDirectoryStore as _, PublishedDirectory, Succession};
use capsule_server::store::UserId;
use uuid::Uuid;

/// The recovery key and the anchor one secret derives.
pub(crate) type Secret = (HybridSigningKey, RecoveryAnchor);

/// Every key one account holds.
pub(crate) struct Owner {
    /// The account.
    pub(crate) id: Uuid,
    /// Its identity key.
    pub(crate) identity: HybridSigningKey,
    device: Uuid,
    signer: HybridSigningKey,
}

impl Owner {
    /// Keys for the account the fixture seeds.
    pub(crate) fn seeded() -> Self {
        Self::of(&super::user())
    }

    /// Keys for `user`, whose id must be a UUID.
    pub(crate) fn of(user: &UserId) -> Self {
        Self {
            id: Uuid::parse_str(user.as_str()).expect("an account id"),
            identity: HybridSigningKey::generate(),
            device: Uuid::now_v7(),
            signer: HybridSigningKey::generate(),
        }
    }

    /// The recovery key `text` derives, at the lowest cost.
    pub(crate) fn secret(&self, text: &str) -> Secret {
        let cheap = Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        };
        RecoveryAnchor::mint(text.as_bytes(), cheap, self.id).expect("derives")
    }

    /// A directory at `version` that lists the device, revoked or not, and names `recovery`.
    pub(crate) fn directory(
        &self,
        version: u64,
        revoked: bool,
        recovery: Option<&Secret>,
        changes: Vec<KeyChange>,
    ) -> Vec<u8> {
        let directory: DeviceDirectory = DirectoryCore {
            user_id: self.id,
            directory_version: version,
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
            devices: vec![DeviceEntry {
                device_id: self.device,
                dsk_public: self.signer.verifying_key(),
                dek_public: None,
                added_at: "2026-01-01T00:00:00Z".to_owned(),
                revoked_at: revoked.then(|| "2026-01-02T00:00:00Z".to_owned()),
                unknown: Default::default(),
            }],
            recovery: recovery.map(|(_, anchor)| DirectoryRecovery {
                anchor: anchor.clone(),
                changes,
            }),
            unknown: Default::default(),
        }
        .sign(&self.identity);
        capsule_core::cbor::to_canonical_vec(&directory).expect("a directory serializes")
    }

    /// Put a directory with the device straight into the store, over whatever is there.
    pub(crate) async fn publish(&self, fixture: &super::Fixture, version: u64, revoked: bool) {
        self.publish_naming(fixture, version, revoked, None).await;
    }

    /// [`publish`](Self::publish), of a directory that names `recovery`.
    pub(crate) async fn publish_naming(
        &self,
        fixture: &super::Fixture,
        version: u64,
        revoked: bool,
        recovery: Option<&Secret>,
    ) {
        let user = UserId::new(self.id.to_string());
        let held = fixture.directories.fetch(&user).await.expect("answers");
        fixture
            .directories
            .publish(
                PublishedDirectory {
                    revoked: None,
                    user_id: user,
                    directory_version: version,
                    document: self.directory(version, revoked, recovery, Vec::new()),
                    identity_key: self.identity.verifying_key().to_bytes(),
                    published_at: jiff::Timestamp::UNIX_EPOCH,
                },
                held.map(|held| Succession {
                    version: held.directory_version,
                    rotated_from: None,
                }),
            )
            .await
            .expect("publishes");
    }

    /// A root escrow at `generation` holding `fill`, under `new`. The recovery key of `old`
    /// authorizes it, or the identity key where there is none.
    pub(crate) fn root(
        &self,
        generation: u64,
        fill: u8,
        new: &Secret,
        old: Option<&Secret>,
    ) -> Vec<u8> {
        let blobs = RootBlobs {
            wrapped_master: vec![fill; 96],
            sealed_identity: vec![!fill; 128],
        };
        self.root_of(blobs, generation, new, old).to_bytes()
    }

    /// [`root`](Self::root), of these blobs.
    pub(crate) fn root_of(
        &self,
        blobs: RootBlobs,
        generation: u64,
        new: &Secret,
        old: Option<&Secret>,
    ) -> RootEscrow {
        let (authority, by) = match old {
            Some((key, _)) => (RootAuthority::Recovery, key),
            None => (RootAuthority::Identity, &self.identity),
        };
        RootEscrow::sign(
            blobs,
            self.id,
            generation,
            new.1.clone(),
            &new.0,
            authority,
            by,
        )
    }

    /// `sealed` as `album`'s key escrow at `generation`, signed by the device.
    pub(crate) fn album(&self, album: &str, generation: u64, sealed: Vec<u8>) -> Vec<u8> {
        let author = Author {
            user_id: self.id,
            device_id: self.device,
        };
        let album = Uuid::parse_str(album).expect("an album id");
        AlbumEscrow::sign(sealed, album, generation, &author, &self.signer)
            .expect("signs")
            .to_bytes()
    }

    /// The signed step from this owner's identity key to `next`.
    pub(crate) fn rotation(&self, by: &Secret, next: &HybridSigningKey, version: u64) -> KeyChange {
        KeyChange::sign(
            &by.0,
            self.id,
            ChangedKey::Identity,
            self.identity.verifying_key(),
            next.verifying_key(),
            version,
        )
    }
}
