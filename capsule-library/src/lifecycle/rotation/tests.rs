use tempfile::TempDir;

use super::super::sync_apply::tests::pair;
use super::*;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

fn epoch_of(ws: &Workspace, album: Uuid) -> u32 {
    ws.album(&album).unwrap().current_epoch
}

/// The moment `days` after now, and a minute.
fn after(days: i64) -> Timestamp {
    Timestamp::now() + SignedDuration::from_hours(24 * days) + SignedDuration::from_mins(1)
}

#[test]
fn an_album_rotates_thirty_days_after_its_epoch_opened() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let none = HashSet::new();
    assert!(ws.rotate_due_albums(after(29), &none).unwrap().is_empty());

    // The time is kept over a restart.
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.rotate_due_albums(after(30), &none).unwrap(), [album]);
    assert_eq!(epoch_of(&ws, album), 2);
    assert!(ws.rotate_due_albums(after(29), &none).unwrap().is_empty());
}

/// The server would refuse what is still to be sent, so the album waits for it.
#[test]
fn an_album_with_something_to_send_waits_and_holds_up_no_other() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let waits = ws.create_album("Trip").unwrap();
    let turns = ws.create_album("Home").unwrap();
    let unsettled = HashSet::from([waits]);
    let rotated = ws.rotate_due_albums(after(30), &unsettled).unwrap();
    assert_eq!(rotated, [turns]);
    assert_eq!(epoch_of(&ws, waits), 1);
    let rotated = ws.rotate_due_albums(after(30), &HashSet::from([turns]));
    assert_eq!(rotated.unwrap(), [waits]);
}

/// Two devices that both rotated would hold different keys for one epoch. Once the other is
/// revoked, this one goes on.
#[test]
fn nothing_rotates_while_the_account_has_another_device() {
    let mut pair = pair();
    let none = HashSet::new();
    assert!(
        pair.b
            .rotate_due_albums(after(30), &none)
            .unwrap()
            .is_empty()
    );

    let other = pair.a.account.device.device_id;
    let mut core = pair.b.directory.core.clone();
    core.directory_version += 1;
    for device in &mut core.devices {
        if device.device_id == other {
            device.revoked_at = Some("2026-06-01T00:00:00Z".into());
        }
    }
    pair.b.directory = core.sign(&pair.b.account.user_ik);
    let rotated = pair.b.rotate_due_albums(after(30), &none).unwrap();
    assert_eq!(rotated, [pair.album]);
}

/// A clock that was wrong must not hold the album in one epoch, nor end it early.
#[test]
fn an_epoch_opened_at_an_unknown_time_or_in_the_future_starts_its_interval_now() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let none = HashSet::new();
    for opened in [None, Some(after(4000).as_second())] {
        let epoch = epoch_of(&ws, album);
        ws.albums.get_mut(&album).unwrap().epoch_opened_at = opened;
        assert!(ws.rotate_due_albums(after(0), &none).unwrap().is_empty());
        assert!(ws.rotate_due_albums(after(29), &none).unwrap().is_empty());
        assert_eq!(ws.rotate_due_albums(after(31), &none).unwrap(), [album]);
        assert_eq!(epoch_of(&ws, album), epoch + 1);
    }
}

/// An album without the admin key cannot open an epoch. It has no schedule.
#[test]
fn a_read_only_album_has_no_schedule() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    ws.albums.get_mut(&album).unwrap().admin = None;
    let rotated = ws.rotate_due_albums(after(400), &HashSet::new()).unwrap();
    assert!(rotated.is_empty());
}
