use std::collections::BTreeSet;

use capsule_core::crypto::authority::{Admission, ReferenceAuthority};

use super::super::admission::tests::revoke;
use super::super::sync_apply::tests::{adopted_pair, entry, head_wire, pair};
use super::*;
use crate::lifecycle::FeedRecords;

/// Leave `ws` without the sets of `album`'s closed epochs, as a recovery from an escrow that had no
/// room for them does.
fn forget_sets(ws: &mut Workspace, album: Uuid) {
    let authority = ws.authority(&album).unwrap();
    let mut ledger = authority.as_reference().unwrap().to_ledger();
    ledger.records.clear();
    let held: BTreeSet<u32> = ws.albums[&album].amks.keys().copied().collect();
    let authority = ReferenceAuthority::from_ledger(&ledger, &held).unwrap();
    ws.authorities.insert(album, authority.into());
}

fn epochs(album_id: Uuid, epochs: &[u32]) -> Vec<ClosedEpoch> {
    let named = |epoch: &u32| ClosedEpoch {
        album_id,
        epoch: *epoch,
    };
    epochs.iter().map(named).collect()
}

/// The set of an epoch is rebuilt from the records the library holds, every change included, and is
/// there after a restart. From then on a late record is told from an admitted one.
#[test]
fn a_set_is_rebuilt_from_what_the_library_holds() {
    let mut pair = pair();
    let album = pair.album;
    pair.a.set_caption(&pair.asset, "Lake").unwrap();
    pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap();
    forget_sets(&mut pair.a, album);
    let other = (Uuid::from_u128(9), Hash32::from_bytes([9; 32]));
    let standing = |ws: &Workspace| {
        let authority = ws.authority(&album).unwrap();
        authority.admission(AmkVersion(1), &other.0, &other.1)
    };
    assert_eq!(standing(&pair.a), Admission::Unknown);

    let outcome = pair.a.rebuild_admitted().unwrap();

    assert_eq!(outcome.rebuilt, epochs(album, &[1]));
    assert_eq!(outcome.unknown, []);
    assert_eq!(standing(&pair.a), Admission::Late);
    let authority = pair.a.authority(&album).unwrap();
    assert_eq!(authority.records_of(AmkVersion(1)).unwrap().len(), 2);
    let stored = pair.a.album_store_snapshot().unwrap();
    pair.a.apply_album_store(&stored);
    assert_eq!(pair.a.rebuild_admitted().unwrap(), Rebuilt::default());
}

/// A record admitted late is in the set of the epoch that was open then, and not of its own. Finding
/// that one tells what the earlier epoch was closed over.
#[test]
fn a_set_with_a_late_record_tells_the_one_before_it() {
    let mut pair = pair();
    let album = pair.album;
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    pair.adopt_create();
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let late = pair.b.authority(&album).unwrap().records_of(AmkVersion(2));
    assert_eq!(late.unwrap().len(), 1);
    forget_sets(&mut pair.b, album);

    let outcome = pair.b.rebuild_admitted().unwrap();

    assert_eq!(outcome.rebuilt, epochs(album, &[1, 2]));
    assert_eq!(outcome.unknown, []);
}

/// A set that names a record this library no longer has cannot be rebuilt, and is reported.
#[test]
fn a_set_that_cannot_be_rebuilt_is_reported_and_not_made_up() {
    let mut pair = pair();
    let album = pair.album;
    pair.a.rotate_epoch(album, &FeedRecords::default()).unwrap();
    forget_sets(&mut pair.a, album);
    pair.a.assets.remove(&pair.asset);

    let outcome = pair.a.rebuild_admitted().unwrap();

    assert_eq!(outcome.rebuilt, []);
    assert_eq!(outcome.unknown, epochs(album, &[1]));
    let authority = pair.a.authority(&album).unwrap();
    assert!(authority.records_of(AmkVersion(1)).is_none());
}

/// A photo the library holds with a late change of a device revoked since is listed with who signed
/// what, until the user admits it.
#[test]
fn a_held_photo_with_a_late_change_is_listed_until_the_user_admits_it() {
    let (mut pair, _) = adopted_pair();
    let (album, asset) = (pair.album, pair.asset);
    pair.b.rotate_epoch(album, &FeedRecords::default()).unwrap();
    let head = pair.b.asset(&asset).unwrap().chain.head();
    pair.a.set_caption(&asset, "Lake").unwrap();
    let wire = head_wire(&pair.a, asset);
    // Without the write key the record is held and not admitted.
    let key = pair.b.albums.get_mut(&album).unwrap().write_tier.take();
    pair.b
        .adopt_remote_head(entry(album, &wire, head).head())
        .unwrap();
    let maker = pair.a.device_id();
    revoke(&mut pair.b, maker);

    let late = pair.b.late_assets();
    assert_eq!(late.len(), 1);
    assert_eq!((late[0].asset_id, late[0].album_id), (asset, album));
    let [record] = &late[0].records[..] else {
        panic!("{late:?}");
    };
    assert_eq!(record.action, Action::MetadataUpdate);
    assert_eq!(record.device_id, maker);
    assert!(matches!(
        pair.b.admit_held_asset(&asset),
        Err(LifecycleError::AlbumReadOnly(_))
    ));

    pair.b.albums.get_mut(&album).unwrap().write_tier = key;
    assert_eq!(pair.b.admit_held_asset(&asset).unwrap(), 1);
    assert_eq!(pair.b.late_assets(), []);
    assert_eq!(pair.b.admit_held_asset(&asset).unwrap(), 0);
    assert!(matches!(
        pair.b.admit_held_asset(&Uuid::now_v7()),
        Err(LifecycleError::NotFound(_))
    ));
}
