//! Removing copies of one file.

use std::fs;

use tempfile::TempDir;

use super::*;
use crate::lifecycle::derivatives::tests::jpeg;
use crate::lifecycle::fast_workspace;

struct Fixture {
    _lib: TempDir,
    ws: Workspace,
    albums: [Uuid; 3],
    copies: [Uuid; 3],
}

/// One file imported three times, into three albums.
fn thrice() -> Fixture {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let file = src.path().join("harbour.jpg");
    fs::write(&file, jpeg(64, 48, None)).unwrap();
    let mut ws = fast_workspace(lib.path());
    let albums = ["Trip", "Family", "Work"].map(|name| ws.create_album(name).unwrap());
    let copies = albums.map(|album| ws.import_asset(album, &file).unwrap());
    Fixture {
        _lib: lib,
        ws,
        albums,
        copies,
    }
}

fn rate(ws: &mut Workspace, asset: &Uuid, stars: u8) {
    let stamp = ws.next_stamp(asset).unwrap();
    ws.append_lifecycle(asset, Action::MetadataUpdate, None, |sidecar, _| {
        sidecar.rating.set(stars, stamp);
    })
    .unwrap();
}

fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

#[test]
fn the_copy_kept_is_in_every_album_with_all_that_was_written() {
    let Fixture {
        _lib,
        mut ws,
        albums,
        copies: [keep, second, third],
    } = thrice();
    let groups = ws.duplicates();
    assert_eq!(groups.len(), 1);
    assert_eq!((groups[0].entries.len(), groups[0].originals), (3, 3));

    let early = "2001-02-03T04:05:06Z";
    ws.tag_add(&keep, "sea").unwrap();
    rate(&mut ws, &keep, 2);
    ws.set_capture_timestamp(&keep, "2010-01-01T00:00:00Z".parse().unwrap())
        .unwrap();
    ws.tag_add(&second, "boats").unwrap();
    rate(&mut ws, &second, 5);
    ws.set_caption(&third, "The harbour").unwrap();
    ws.set_capture_timestamp(&third, early.parse().unwrap())
        .unwrap();

    let done = ws.merge_duplicates(&keep, &[], 30).unwrap();
    assert_eq!(done.removed, sorted(vec![second, third]));
    assert_eq!(done.added.len(), 2);
    assert_eq!(sorted(ws.photo_albums(&keep)), sorted(albums.to_vec()));
    assert!(ws.duplicates().is_empty(), "one original is left");
    for entry in ws.photo_entries(&keep).iter().filter(|e| !e.trashed) {
        let sidecar = &ws.asset(&entry.asset_id).unwrap().sidecar;
        let tags: Vec<String> = sidecar.tags_user.value().into_iter().collect();
        assert_eq!(tags, ["boats", "sea"]);
        assert_eq!(sidecar.rating.get(), Some(&5));
        assert_eq!(sidecar.caption.get().unwrap(), "The harbour");
        assert_eq!(sidecar.effective_capture_timestamp(), early);
    }

    // Each copy went by a signed delete, and comes back as any other photo in the trash does.
    ws.restore(&second).unwrap();
    assert_eq!(ws.duplicates().len(), 1);
}

#[test]
fn only_the_copies_named_are_removed_and_entries_of_one_original_are_no_copies() {
    let Fixture {
        _lib,
        mut ws,
        albums,
        copies: [keep, second, third],
    } = thrice();
    let done = ws.merge_duplicates(&keep, &[second], 30).unwrap();
    assert_eq!(done.removed, [second]);
    assert_eq!(ws.duplicates()[0].originals, 2);

    let entry = done.added[0].asset_id;
    let refused = ws.merge_duplicates(&keep, &[third, entry], 30);
    assert!(matches!(
        refused,
        Err(LifecycleError::NotADuplicate { asset_id, .. }) if asset_id == entry
    ));
    assert!(
        ws.trash_entry(&third).is_none(),
        "a refusal removes nothing"
    );

    // Cut off after the entry was made, the run finds it and makes no other.
    ws.new_entry(&keep, albums[2]).unwrap();
    let done = ws.merge_duplicates(&keep, &[], 30).unwrap();
    assert!(done.added.is_empty());
    assert_eq!(done.removed, [third]);
    assert_eq!(ws.photo_albums(&keep).len(), 3);
}
