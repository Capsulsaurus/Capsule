//! The album port and the authority it grounds.

use std::sync::Arc;

use super::authority::ProvisionedAuthority;
use super::*;
use crate::directory::{DeviceDirectoryStore, InMemoryDeviceDirectory, PublishedDirectory};
use crate::store::UserId;
use crate::upload::{AlbumWriteAccess, WriteAuthority, WriteRole};

/// The account every case provisions under.
fn owner() -> OwnerId {
    OwnerId::new("01937b7c-0000-7000-8000-000000000001")
}

/// A derived album id.
/// The owner, as the account that calls.
fn caller() -> UserId {
    UserId::new(owner().as_str())
}

fn album() -> AlbumId {
    AlbumId::new("0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35")
}

/// A record for `who`.
fn record(who: &OwnerId) -> AlbumRecord {
    AlbumRecord {
        retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
        album_id: album(),
        owner_id: who.clone(),
        protocol_version: "2026-01-01".to_owned(),
        upgrade: None,
        created_at: Timestamp::UNIX_EPOCH,
    }
}

#[tokio::test]
async fn provisioning_is_idempotent_for_its_owner() {
    let albums = InMemoryAlbums::new();

    assert!(matches!(
        albums.provision(record(&owner())).await.expect("provision"),
        ProvisionOutcome::Created(_)
    ));
    assert!(
        matches!(
            albums.provision(record(&owner())).await.expect("provision"),
            ProvisionOutcome::AlreadyProvisioned(_)
        ),
        "the same id arrives from every device the user owns and again after a recovery, so \
         re-provisioning must be a success that writes nothing"
    );
}

#[tokio::test]
async fn an_id_bound_elsewhere_is_refused_without_saying_why() {
    let albums = InMemoryAlbums::new();
    albums
        .provision(record(&OwnerId::new("somebody-else")))
        .await
        .expect("provision");

    assert_eq!(
        albums.provision(record(&owner())).await.expect("provision"),
        ProvisionOutcome::NotAvailable,
        "a derived album id is unguessable before creation, so a refusal that distinguished \
         'taken' from any other reason would be an existence oracle over other accounts' ids"
    );
}

#[test]
fn only_a_canonical_uuid_is_an_album_id() {
    assert!(is_canonical_album_id(
        "0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35"
    ));
    for spelling in [
        "0198F3C2-9C4A-7B3D-8F21-4D7C9A1B2E35",
        "{0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35}",
        "urn:uuid:0198f3c2-9c4a-7b3d-8f21-4d7c9a1b2e35",
        "0198f3c29c4a7b3d8f214d7c9a1b2e35",
        "not-a-uuid",
    ] {
        assert!(
            !is_canonical_album_id(spelling),
            "{spelling:?} round-trips to a different string, so two devices deriving the same \
             album would disagree about its name"
        );
    }
}

// -------------------------------------------------------------------------------------------
// The authority
// -------------------------------------------------------------------------------------------

/// A directory for `user` carrying `device`, added at `added_at` and revoked at `revoked_at`.
fn directory(
    user: &UserId,
    device: uuid::Uuid,
    added_at: &str,
    revoked_at: Option<&str>,
) -> Vec<u8> {
    use capsule_core::crypto::keys::{
        DeviceDirectory, DeviceEntry, DirectoryCore, HybridSigningKey,
    };

    let signing = HybridSigningKey::generate();
    let entry = DeviceEntry {
        device_id: device,
        dsk_public: signing.verifying_key(),
        dek_public: None,
        added_at: added_at.to_owned(),
        revoked_at: revoked_at.map(str::to_owned),
        unknown: Default::default(),
    };
    let directory: DeviceDirectory = DirectoryCore {
        user_id: uuid::Uuid::parse_str(user.as_str()).expect("a uuid"),
        directory_version: 1,
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        devices: vec![entry],
        recovery: None,
        unknown: Default::default(),
    }
    .sign(&signing);
    capsule_core::cbor::to_canonical_vec(&directory).expect("a directory serializes")
}

/// The authority over two freshly seeded stores.
fn authority(
    albums: Arc<InMemoryAlbums>,
    directories: Arc<InMemoryDeviceDirectory>,
) -> ProvisionedAuthority {
    ProvisionedAuthority::new(
        albums,
        directories,
        Arc::new(crate::membership::InMemoryMembership::new()),
        std::sync::Arc::new(crate::store::SystemClock),
    )
}

#[tokio::test]
async fn an_album_is_writable_by_the_account_it_was_provisioned_to() {
    let albums = Arc::new(InMemoryAlbums::new());
    albums.provision(record(&owner())).await.expect("provision");
    let authority = authority(albums, Arc::new(InMemoryDeviceDirectory::new()));

    assert_eq!(
        authority
            .album_write_access(&caller(), &album())
            .await
            .expect("the authority answers"),
        AlbumWriteAccess::Writable {
            retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
            owner_id: owner(),
            role: WriteRole::Owner,
            quiescing_under: None,
            protocol_pin: "2026-01-01".to_owned()
        },
        "the pin is the album's own, which is what invariant 6 compares a write against"
    );
    assert_eq!(
        authority
            .album_write_access(&UserId::new("somebody-else"), &album())
            .await
            .expect("the authority answers"),
        AlbumWriteAccess::Denied,
    );
    assert_eq!(
        authority
            .album_write_access(
                &caller(),
                &AlbumId::new("0198f3c2-0000-7b3d-8f21-4d7c9a1b2e35")
            )
            .await
            .expect("the authority answers"),
        AlbumWriteAccess::Denied,
        "an unprovisioned album and somebody else's are one answer",
    );
}

#[tokio::test]
async fn invariant_seven_reads_the_directory_in_force() {
    let user = UserId::new("01937b7c-0000-7000-8000-000000000001");
    let device = uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f").expect("a uuid");
    let directories = Arc::new(InMemoryDeviceDirectory::new());
    directories
        .publish(
            PublishedDirectory {
                revoked: None,
                user_id: user.clone(),
                directory_version: 1,
                document: directory(&user, device, "2026-03-04T05:06:07Z", None),
                // The authority reads a *stored* directory, which the publish path has already
                // anchored and verified; these cases seed the store directly, so the
                // anchor is only along for the ride.
                identity_key: Vec::new(),
                published_at: Timestamp::UNIX_EPOCH,
            },
            None,
        )
        .await
        .expect("publish");
    let authority = authority(Arc::new(InMemoryAlbums::new()), directories);

    assert_eq!(
        authority
            .device_in_force(&user, device)
            .await
            .expect("the authority answers"),
        crate::upload::DeviceInForce::judge(
            authority
                .device_directory(&user)
                .await
                .expect("the authority answers")
                .as_ref(),
            device,
        )
        .ok(),
        "the published directory is what decides"
    );
    assert!(
        authority
            .device_in_force(&user, device)
            .await
            .expect("the authority answers")
            .is_some()
    );

    let unknown = uuid::Uuid::parse_str("018f3f1e-0000-7c9d-8e2f-1a2b3c4d5e6f").expect("a uuid");
    assert_eq!(
        authority
            .device_in_force(&user, unknown)
            .await
            .expect("the authority answers"),
        None,
    );
}

#[tokio::test]
async fn a_revoked_device_may_not_sign_new_manifests() {
    let user = UserId::new("01937b7c-0000-7000-8000-000000000001");
    let device = uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f").expect("a uuid");
    let directories = Arc::new(InMemoryDeviceDirectory::new());
    directories
        .publish(
            PublishedDirectory {
                revoked: None,
                user_id: user.clone(),
                directory_version: 1,
                document: directory(
                    &user,
                    device,
                    "2026-03-04T05:06:07Z",
                    Some("2026-04-01T00:00:00Z"),
                ),
                identity_key: Vec::new(),
                published_at: Timestamp::UNIX_EPOCH,
            },
            None,
        )
        .await
        .expect("publish");

    assert_eq!(
        authority(Arc::new(InMemoryAlbums::new()), directories)
            .device_in_force(&user, device)
            .await
            .expect("the authority answers"),
        None,
        "the entry is retained so manifests signed before revocation stay verifiable, but the \
         device may not sign new ones"
    );
}

#[tokio::test]
async fn an_account_with_no_published_directory_has_no_device() {
    let user = UserId::new("01937b7c-0000-7000-8000-000000000001");
    let device = uuid::Uuid::parse_str("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f").expect("a uuid");

    assert_eq!(
        authority(
            Arc::new(InMemoryAlbums::new()),
            Arc::new(InMemoryDeviceDirectory::new()),
        )
        .device_in_force(&user, device)
        .await
        .expect("the authority answers"),
        None,
        "an account that has published nothing vouches for no device"
    );
}

/// A writer on the roster writes under the owner's namespace; everyone else is one `Denied`.
///
/// Answered from the membership port. A reader, a former member and a stranger get the same
/// answer an unprovisioned album gets, so the refusal says nothing about the roster.
#[tokio::test]
async fn a_writer_member_writes_under_the_owner_and_nobody_else_writes_at_all() {
    use crate::membership::{InMemoryMembership, MemberRole, MembershipStore as _, RosterRecord};

    let albums = Arc::new(InMemoryAlbums::new());
    albums.provision(record(&owner())).await.expect("provision");
    let members = Arc::new(InMemoryMembership::new());
    let writer = UserId::new("member-writer");
    let reader = UserId::new("member-reader");
    let former = UserId::new("member-former");
    let roster = |version: u64, epoch: u64| RosterRecord {
        album_id: album(),
        roster_version: version,
        amk_epoch: epoch,
        attested_by_device: uuid::Uuid::from_u128(0xD1),
        received_at: jiff::Timestamp::UNIX_EPOCH,
        document: format!("v{version}").into_bytes(),
    };
    members
        .apply_roster(
            roster(1, 1),
            vec![
                (writer.clone(), MemberRole::Writer),
                (reader.clone(), MemberRole::Reader),
                (former.clone(), MemberRole::Writer),
            ],
        )
        .await
        .expect("applied");
    members
        .apply_roster(
            roster(2, 2),
            vec![
                (writer.clone(), MemberRole::Writer),
                (reader.clone(), MemberRole::Reader),
            ],
        )
        .await
        .expect("applied");
    let authority = ProvisionedAuthority::new(
        albums,
        Arc::new(InMemoryDeviceDirectory::new()),
        members,
        std::sync::Arc::new(crate::store::SystemClock),
    );

    assert_eq!(
        authority
            .album_write_access(&writer, &album())
            .await
            .expect("the authority answers"),
        AlbumWriteAccess::Writable {
            retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
            owner_id: owner(),
            role: WriteRole::Member,
            quiescing_under: None,
            protocol_pin: "2026-01-01".to_owned()
        },
        "a writer member is filed under the owner, with the album's own pin"
    );
    for (who, why) in [
        (reader, "a reader may read and not write"),
        (former, "a former member is a stranger to the write path"),
        (UserId::new("stranger"), "an account never on the roster"),
    ] {
        assert_eq!(
            authority
                .album_write_access(&who, &album())
                .await
                .expect("the authority answers"),
            AlbumWriteAccess::Denied,
            "{why}"
        );
    }
}
