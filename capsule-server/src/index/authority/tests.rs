use super::*;
use crate::index::conformance::{blob, draft, pending, suite_signer};
use crate::index::memory::InMemoryAssetIndex;
use crate::index::{AssetIndex, Custody};
use crate::store::BlobRole;

/// An index built over no authority has nothing to decide a request's write on, so it refuses.
#[tokio::test]
async fn an_index_given_no_authority_refuses_a_requests_write() {
    let index = InMemoryAssetIndex::new();
    let row = pending("bare", 1);
    let asset = row.asset_id.clone();
    let authority = WritePrecondition {
        uploader: UserId::new("bare-writer"),
        device: Uuid::nil(),
        album: row.album_id.clone(),
        owner: row.owner_id.clone(),
        protocol_pin: row.protocol_version.clone(),
        owners_delete: false,
    };
    index.reserve(row).await.expect("reserve");
    let original = blob(BlobRole::Original, "bare-o");
    let draft = draft("bare", 1, "u1", &original);
    let signer = suite_signer();
    let custody = Custody {
        draft: &draft,
        signer: &signer,
        authority: &authority,
    };
    assert!(
        index
            .record_blob_with_receipt(&asset, original, custody)
            .await
            .is_err()
    );
    let held = index.read(&asset).await.expect("read").expect("reserved");
    assert!(held.blobs.is_empty());
}

/// The owner needs no roster seat, and a seat does not stand in for a device.
#[test]
fn the_owner_writes_without_a_seat_and_nobody_without_a_device() {
    let authority = WritePrecondition {
        uploader: UserId::new("owner"),
        device: Uuid::nil(),
        album: AlbumId::new("album"),
        owner: OwnerId::new("owner"),
        protocol_pin: "2026-01-01".to_owned(),
        owners_delete: false,
    };
    let album = AlbumRecord {
        retention_secs: capsule_core::sidecar::MIN_ALBUM_RETENTION_SECS,
        album_id: authority.album.clone(),
        owner_id: authority.owner.clone(),
        protocol_version: authority.protocol_pin.clone(),
        created_at: jiff::Timestamp::UNIX_EPOCH,
        upgrade: None,
    };
    let writer = Membership::Member {
        role: MemberRole::Writer,
        granted_epoch: 1,
    };
    assert_eq!(
        authority.judge(Some(&album), &writer, None),
        Err(AuthorityFault::DeviceNotAuthorized)
    );
    let directory = crate::index::conformance::stand_directory(&authority.uploader, 1, true, false);
    let authority = WritePrecondition {
        device: Uuid::from_u128(0x0193_7b7c_0000_7000_8000_0000_0000_00d1),
        ..authority
    };
    assert_eq!(
        authority.judge(Some(&album), &Membership::Never, Some(&directory)),
        Ok(())
    );
    assert_eq!(
        authority.judge(None, &writer, Some(&directory)),
        Err(AuthorityFault::AlbumNotWritable)
    );
}
