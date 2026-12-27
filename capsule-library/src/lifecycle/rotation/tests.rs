use capsule_core::crypto::authority::AlbumAuthority as _;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use tempfile::TempDir;

use super::super::admission::tests::revoke;
use super::super::sync_apply::tests::{entry, head_wire, pair};
use super::*;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

fn epoch_of(ws: &Workspace, album: Uuid) -> u32 {
    ws.album(&album).unwrap().current_epoch
}

/// 2026-01-01.
const NEW_YEAR: i64 = 1_767_225_600;

/// The moment `days` and a minute after `start`.
fn after(start: i64, days: i64) -> Timestamp {
    Timestamp::from_second(start).unwrap()
        + SignedDuration::from_hours(24 * days)
        + SignedDuration::from_mins(1)
}

/// When the album's epoch opened, as the library recorded it.
fn opened(ws: &Workspace, album: Uuid) -> i64 {
    ws.album(&album).unwrap().epoch_opened_at.unwrap()
}

/// Rotate what is due at `now`, for a library that holds all the feed does.
fn rotate_due(ws: &mut Workspace, now: Timestamp, unsettled: &HashSet<Uuid>) -> Vec<Uuid> {
    let due = ws.albums_due(now, unsettled).unwrap();
    let done = ws.rotate_albums(&due, &FeedRecords::default()).unwrap();
    assert!(done.waiting.is_empty(), "{done:?}");
    done.rotated
}

#[test]
fn an_album_rotates_thirty_days_after_its_epoch_opened() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let none = HashSet::new();
    let first = opened(&ws, album);
    assert!(rotate_due(&mut ws, after(first, 29), &none).is_empty());

    // The time is kept over a restart.
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(rotate_due(&mut ws, after(first, 30), &none), [album]);
    assert_eq!(epoch_of(&ws, album), 2);
    let second = opened(&ws, album);
    assert!(rotate_due(&mut ws, after(second, 29), &none).is_empty());
}

/// The server would refuse what is still to be sent, so the album waits for it.
#[test]
fn an_album_with_something_to_send_waits_and_holds_up_no_other() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let waits = ws.create_album("Trip").unwrap();
    let turns = ws.create_album("Home").unwrap();
    let unsettled = HashSet::from([waits]);
    let due = after(opened(&ws, turns), 30);
    let rotated = rotate_due(&mut ws, due, &unsettled);
    assert_eq!(rotated, [turns]);
    assert_eq!(epoch_of(&ws, waits), 1);
    let rotated = rotate_due(&mut ws, due, &HashSet::from([turns]));
    assert_eq!(rotated, [waits]);
}

/// Two devices that both rotated would hold different keys for one epoch. Once the other is
/// revoked, this one goes on.
#[test]
fn nothing_rotates_while_the_account_has_another_device() {
    let mut pair = pair();
    let none = HashSet::new();
    let due = after(opened(&pair.b, pair.album), 30);
    assert!(rotate_due(&mut pair.b, due, &none).is_empty());

    revoke(&mut pair.b, pair.a.device_id());
    assert_eq!(rotate_due(&mut pair.b, due, &none), [pair.album]);
}

/// The device that rotates synced the photo of another device and never took it into its library.
/// Once that device is revoked nobody admits the photo by itself, so the closing has to.
#[test]
fn a_rotation_admits_what_only_the_feed_holds() {
    let mut pair = pair();
    revoke(&mut pair.b, pair.a.device_id());
    let wire = head_wire(&pair.a, pair.asset);
    let mut feed = FeedRecords::default();
    pair.b
        .note_feed_chain(
            &mut feed,
            pair.album,
            pair.asset,
            std::slice::from_ref(&wire.manifest_cbor),
        )
        .unwrap();
    assert!(feed.settles(&pair.asset));
    let done = pair.b.rotate_albums(&[pair.album], &feed).unwrap();
    assert_eq!(done.rotated, [pair.album]);
    let applied = pair.b.apply_remote_entry(entry(pair.album, &wire, None));
    assert!(applied.as_ref().unwrap().facts().is_some(), "{applied:?}");
}

/// A create that could not be read, and one of a device this one has not heard of, may be honest.
/// The epoch stays open until they are settled, and a forged one holds up nothing.
#[test]
fn an_album_waits_while_the_feed_holds_a_create_that_may_still_verify() {
    let mut pair = pair();
    let wire = head_wire(&pair.a, pair.asset);
    let (album, asset) = (pair.album, pair.asset);
    let known = pair.b.directory.core.clone();
    let mut alone = known.clone();
    let maker = pair.a.account.device.device_id;
    alone.devices.retain(|device| device.device_id != maker);
    pair.b.directory = alone.sign(&pair.b.account.user_ik);

    let mut unread = FeedRecords::default();
    unread.unsettle(album, asset);
    let mut unknown = FeedRecords::default();
    let note = |b: &Workspace, feed: &mut FeedRecords, create: &[u8]| {
        b.note_feed_chain(feed, album, asset, &[create.to_vec()])
            .unwrap();
    };
    note(&pair.b, &mut unknown, &wire.manifest_cbor);
    for feed in [&unread, &unknown] {
        let done = pair.b.rotate_albums(&[album], feed).unwrap();
        assert!(done.rotated.is_empty());
        let [(waits, LifecycleError::CreatesUnsettled { creates: 1, .. })] = done.waiting[..]
        else {
            panic!("{done:?}");
        };
        assert_eq!((waits, epoch_of(&pair.b, album)), (album, 1));
    }

    // Read again, it verifies. One that never will is no reason to wait.
    pair.b.directory = known.sign(&pair.b.account.user_ik);
    revoke(&mut pair.b, pair.a.device_id());
    note(&pair.b, &mut unread, &wire.manifest_cbor);
    note(&pair.b, &mut unread, b"no record");
    let done = pair.b.rotate_albums(&[album], &unread).unwrap();
    assert_eq!(done.rotated, [album], "{done:?}");
}

/// The keystore cannot be written. The workspace goes on at the epoch the disk has, and what it
/// seals then opens after a restart. The next run closes the epoch over the same creates.
#[test]
fn a_rotation_that_is_not_written_leaves_the_album_at_its_epoch() {
    let mut pair = pair();
    revoke(&mut pair.b, pair.a.device_id());
    let (album, asset) = (pair.album, pair.asset);
    let wire = head_wire(&pair.a, asset);
    let mut feed = FeedRecords::default();
    pair.b
        .note_feed_chain(
            &mut feed,
            album,
            asset,
            std::slice::from_ref(&wire.manifest_cbor),
        )
        .unwrap();

    // A directory that is not empty takes the keystore's place, so nothing can be renamed over it.
    let store = pair.b.root().join(".library/albums.cbor");
    let aside = pair.staging.path().join("albums.cbor");
    std::fs::rename(&store, &aside).unwrap();
    std::fs::create_dir_all(store.join("in-the-way")).unwrap();
    let failed = pair.b.rotate_albums(&[album], &feed);
    assert!(
        matches!(failed, Err(LifecycleError::AlbumStore(_))),
        "{failed:?}"
    );
    assert_eq!(epoch_of(&pair.b, album), 1);
    assert_eq!(pair.b.album(&album).unwrap().amks.len(), 1);
    let authority = pair.b.authority(&album).unwrap();
    assert_eq!(authority.epoch_ceiling().0, 1);

    std::fs::remove_dir_all(&store).unwrap();
    std::fs::rename(&aside, &store).unwrap();
    let photo = pair.staging.path().join("after.jpg");
    std::fs::write(&photo, b"\xFF\xD8\xFF after the failure").unwrap();
    let after = pair.b.import_asset(album, &photo).unwrap();
    let root = pair.b.root().to_path_buf();
    drop(pair.b);
    let mut b = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
    revoke(&mut b, pair.a.device_id());
    assert_eq!(b.verify(&after).unwrap(), VerifyOutcome::Accept);
    assert_eq!(b.rotate_albums(&[album], &feed).unwrap().rotated, [album]);
    let admitted = b.authority(&album).unwrap().records_of(AmkVersion(1));
    assert_eq!(admitted.unwrap().len(), 2);
}

/// A clock that was wrong must not hold the album in one epoch, nor end it early.
#[test]
fn an_epoch_opened_at_an_unknown_time_or_in_the_future_starts_its_interval_now() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let none = HashSet::new();
    for opened in [None, Some(after(NEW_YEAR, 4000).as_second())] {
        let epoch = epoch_of(&ws, album);
        ws.albums.get_mut(&album).unwrap().epoch_opened_at = opened;
        assert!(rotate_due(&mut ws, after(NEW_YEAR, 0), &none).is_empty());
        assert!(rotate_due(&mut ws, after(NEW_YEAR, 29), &none).is_empty());
        assert_eq!(rotate_due(&mut ws, after(NEW_YEAR, 31), &none), [album]);
        assert_eq!(epoch_of(&ws, album), epoch + 1);
    }
}

/// An album without the admin key cannot open an epoch. It has no schedule.
#[test]
fn a_read_only_album_has_no_schedule() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let long_due = after(opened(&ws, album), 400);
    ws.albums.get_mut(&album).unwrap().admin = None;
    let rotated = rotate_due(&mut ws, long_due, &HashSet::new());
    assert!(rotated.is_empty());
}
