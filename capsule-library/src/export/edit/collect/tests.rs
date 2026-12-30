use capsule_core::sidecar::StackRole;

use super::super::tests::{Desk, picture};
use super::*;

impl Desk {
    fn collect(&mut self) -> Collected {
        let folder = self.folder();
        self.ws.collect_edits(&folder, false, &|| {}).unwrap()
    }

    /// The name and the current content of each file attached to `photo`.
    fn attached(&self, photo: &Uuid) -> Vec<(String, Vec<u8>, bool)> {
        let files = self.ws.attached_files(photo).into_iter();
        files
            .map(|file| {
                let path = self.ws.original_path(&file.asset_id).unwrap();
                let bytes = std::fs::read(path).unwrap();
                (file.name.unwrap(), bytes, file.current)
            })
            .collect()
    }

    fn stack(&self, asset: &Uuid) -> Option<(Uuid, StackRole)> {
        let member = self.sidecar(asset).stack_membership.get()?.as_ref()?;
        Some((member.stack_id, member.role))
    }

    fn original(&self, asset: &Uuid) -> Vec<u8> {
        std::fs::read(self.ws.original_path(asset).unwrap()).unwrap()
    }

    /// Collect again and find nothing to do.
    fn is_settled(&mut self) {
        let (before, files) = (self.ws.asset_ids(), self.files());
        let again = self.collect();
        assert!(again.collected.is_empty(), "{again:#?}");
        assert_eq!(again.already_held, 0, "{again:#?}");
        assert_eq!(self.ws.asset_ids(), before);
        assert_eq!(self.files(), files);
    }
}

#[test]
fn a_finished_picture_is_stacked_with_the_photo_it_was_made_of() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("IMG_1.NEF", &picture("raw"))])[0];
    let other = desk.import(&[("IMG_10.NEF", &picture("other"))])[0];
    desk.send(&[photo, other]);
    desk.put("IMG_1_DxO.png", &picture("edited"));
    let report = desk.collect();
    assert!(report.is_complete(), "{report:#?}");
    let [brought] = report.collected.as_slice() else {
        panic!("{report:#?}");
    };
    assert_eq!((brought.kind, brought.photo), (Kind::Picture, photo));
    assert!(brought.stacked);
    let asset = brought.asset.unwrap();
    assert_eq!(desk.name(&asset), "IMG_1_DxO.png");
    assert_eq!(desk.original(&asset), picture("edited"));
    let (stack, role) = desk.stack(&photo).unwrap();
    assert_eq!(role, StackRole::Primary);
    assert_eq!(desk.stack(&asset), Some((stack, StackRole::Member)));
    assert_eq!(desk.stack(&other), None);
    desk.is_settled();

    // A second edit goes into the same stack.
    desk.put("out/IMG_1-2.png", &picture("again"));
    let second = desk.collect().collected[0].asset.unwrap();
    assert_eq!(desk.stack(&second), Some((stack, StackRole::Member)));
    // An export that was made again under its name is one more picture, and none goes.
    desk.put("IMG_1_DxO.png", &picture("edited better"));
    let third = desk.collect().collected[0].asset.unwrap();
    assert_eq!(desk.original(&asset), picture("edited"));
    assert_eq!(desk.original(&third), picture("edited better"));
    desk.is_settled();
}

#[test]
fn an_edited_photo_has_the_time_of_its_photo() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    let taken = "2024-06-01T10:00:00Z";
    desk.ws
        .set_capture_timestamp(&photo, taken.parse().unwrap())
        .unwrap();
    desk.send(&[photo]);
    desk.put("a_edit.png", &picture("2"));
    let asset = desk.collect().collected[0].asset.unwrap();
    let time = |id: &Uuid| desk.sidecar(id).effective_capture_time();
    assert!(time(&asset).is_some());
    assert_eq!(time(&asset), time(&photo));
}

#[test]
fn two_photos_of_one_name_each_get_their_own() {
    let mut desk = Desk::new();
    let first = desk.import(&[("IMG_1.NEF", &picture("1")), ("IMG_1.NEF.dop", b"one")]);
    let second = desk.import(&[("IMG_1.NEF", &picture("2")), ("IMG_1.NEF.dop", b"two")]);
    desk.send(&[first[0], second[0]]);
    desk.put("IMG_1_DxO.png", &picture("of the first"));
    desk.put("IMG_1 (2)_DxO.png", &picture("of the second"));
    desk.put("IMG_1 (2).NEF.dop", b"two, changed");
    desk.put("IMG_1 (2).NEF.cos", b"new");
    let report = desk.collect();
    assert!(report.is_complete(), "{report:#?}");
    let of = |path: &str| {
        let mut all = report.collected.iter();
        all.find(|file| file.path == path).unwrap().photo
    };
    assert_eq!(of("IMG_1_DxO.png"), first[0]);
    assert_eq!(of("IMG_1 (2)_DxO.png"), second[0]);
    assert_eq!(desk.attached(&first[0]).len(), 1);
    // Under the name the photo has in the library, so that the two are versions of one file.
    assert_eq!(
        desk.attached(&second[0]),
        [
            ("IMG_1.NEF.cos".to_owned(), b"new".to_vec(), true),
            ("IMG_1.NEF.dop".to_owned(), b"two, changed".to_vec(), true),
            ("IMG_1.NEF.dop".to_owned(), b"two".to_vec(), false),
        ]
    );
    desk.is_settled();
}

#[test]
fn a_changed_sidecar_is_a_new_version_also_when_it_goes_back() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.NEF", &picture("1")), ("a.NEF.dop", b"one")])[0];
    desk.send(&[photo]);
    for (content, versions) in [(&b"two"[..], 2), (b"one", 3)] {
        desk.put("a.NEF.dop", content);
        let report = desk.collect();
        assert_eq!(report.collected[0].kind, Kind::Attached);
        let held = desk.attached(&photo);
        assert_eq!(held.len(), versions);
        assert_eq!((held[0].1.as_slice(), held[0].2), (content, true));
        desk.is_settled();
    }
    // The XMP that Capsule wrote is a file of the user's once a program changed it.
    desk.put("a.xmp", b"of an editor");
    assert_eq!(desk.collect().collected.len(), 1);
    let held = desk.attached(&photo);
    assert_eq!(held.last().unwrap().0, "a.xmp");
    desk.is_settled();
}

#[test]
fn a_changed_original_replaces_nothing() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.put("a.png", &picture("painted over"));
    let report = desk.collect();
    assert_eq!(report.collected[0].kind, Kind::ChangedPhoto);
    let asset = report.collected[0].asset.unwrap();
    assert_ne!(asset, photo);
    assert_eq!(desk.original(&photo), picture("1"));
    assert_eq!(desk.original(&asset), picture("painted over"));
    assert_eq!(desk.stack(&asset).unwrap().0, desk.stack(&photo).unwrap().0);
    desk.is_settled();
    // The name still stands for the photo.
    desk.put("a_2.png", &picture("2"));
    assert_eq!(desk.collect().collected[0].photo, photo);
}

#[test]
fn a_file_that_is_still_written_waits_for_the_next_collect() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    let whole = picture("edited");
    desk.put("a_short.png", &whole[..whole.len() - 6]);
    desk.put("a_grows.png", &whole);
    let (folder, grows) = (desk.folder(), desk.folder().join("a_grows.png"));
    let more = || std::fs::write(&grows, picture("edited, and longer")).unwrap();
    let report = desk.ws.collect_edits(&folder, false, &more).unwrap();
    assert_eq!(report.unfinished, ["a_grows.png", "a_short.png"]);
    assert!(report.collected.is_empty() && !report.is_complete());
    desk.put("a_short.png", &whole);
    assert_eq!(desk.collect().collected.len(), 2);
}

#[test]
fn a_collect_that_was_cut_off_is_finished_and_doubles_nothing() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.NEF", &picture("1")), ("a.NEF.dop", b"one")])[0];
    desk.send(&[photo]);
    let record = std::fs::read(desk.folder().join(RECORD)).unwrap();
    desk.put("a_DxO.png", &picture("edited"));
    desk.put("a.NEF.dop", b"two");
    let first = desk.collect();
    assert_eq!(first.collected.len(), 2);
    let assets = desk.ws.asset_ids();
    // The record was not written, and one picture not stacked yet.
    desk.put(RECORD, &record);
    let picture = first.collected[0].asset.unwrap();
    desk.ws.set_stack_membership(&picture, None).unwrap();
    let again = desk.collect();
    assert_eq!(
        (again.collected.len(), again.already_held),
        (0, 2),
        "{again:#?}"
    );
    assert_eq!(desk.ws.asset_ids(), assets);
    assert_eq!(
        desk.stack(&picture).unwrap().0,
        desk.stack(&photo).unwrap().0
    );
    desk.is_settled();
}

#[test]
fn a_file_of_no_photo_is_named_and_left() {
    let mut desk = Desk::new();
    let photos = desk.import(&[
        ("a.png", &picture("1")),
        ("a.webp", &picture("2")),
        ("b.png", &picture("3")),
    ]);
    desk.send(&photos);
    desk.ws.soft_delete(&photos[2], 30).unwrap();
    for name in [
        "other.png",
        "a_1.png",
        "a.png_1.png",
        "b_1.png",
        "other.dop",
    ] {
        desk.put(name, &picture(name));
    }
    desk.put("._a_1.png", b"of a Mac");
    let report = desk.collect();
    let left: Vec<_> = report
        .unmatched
        .iter()
        .map(|file| (file.path.as_str(), file.reason))
        .collect();
    assert_eq!(
        left,
        [
            ("a_1.png", UnmatchedReason::SeveralPhotos),
            ("b_1.png", UnmatchedReason::PhotoGone),
            ("other.png", UnmatchedReason::NoPhoto),
            ("other.dop", UnmatchedReason::NoPhoto),
        ]
    );
    assert_eq!(report.collected.len(), 1);
    assert_eq!(report.collected[0].photo, photos[0]);
}

#[test]
fn a_picture_that_was_thrown_away_does_not_come_back() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.put("a_1.png", &picture("edited"));
    let asset = desk.collect().collected[0].asset.unwrap();
    desk.ws.soft_delete(&asset, 30).unwrap();
    desk.is_settled();
    desk.put("a_2.png", &picture("edited"));
    assert_eq!(desk.collect().unmatched[0].reason, UnmatchedReason::InTrash);
}

#[test]
fn the_edit_of_a_hidden_photo_is_hidden() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.ws.set_hidden(&photo, true).unwrap();
    desk.put("a_1.png", &picture("edited"));
    let asset = desk.collect().collected[0].asset.unwrap();
    assert!(desk.ws.is_hidden(&asset));
}

#[test]
fn a_dry_run_says_what_would_come_and_takes_nothing() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.put("a_1.png", &picture("edited"));
    desk.put("a_1.png.dop", b"settings");
    let folder = desk.folder();
    let (assets, record) = (desk.ws.asset_ids(), std::fs::read(folder.join(RECORD)));
    let report = desk.ws.collect_edits(&folder, true, &|| {}).unwrap();
    assert_eq!(report.collected.len(), 2, "{report:#?}");
    assert!(report.collected.iter().all(|file| file.asset.is_none()));
    assert_eq!(desk.ws.asset_ids(), assets);
    assert_eq!(std::fs::read(folder.join(RECORD)).unwrap(), record.unwrap());

    // And the sidecar of a collected picture is attached to that one.
    let report = desk.collect();
    let picture = report.collected[0].asset.unwrap();
    assert_eq!(report.collected[1].photo, picture);
    assert_eq!(desk.attached(&picture)[0].0, "a_1.png.dop");
}

#[test]
fn a_renamed_folder_still_knows_its_photos_and_another_has_no_record() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    let moved = desk.folder().with_file_name("moved");
    std::fs::rename(desk.folder(), &moved).unwrap();
    std::fs::write(moved.join("a_1.png"), picture("edited")).unwrap();
    let report = desk.ws.collect_edits(&moved, false, &|| {}).unwrap();
    assert_eq!(report.collected[0].photo, photo);
    std::fs::create_dir(desk.folder()).unwrap();
    let folder = desk.folder();
    let refused = desk.ws.collect_edits(&folder, false, &|| {});
    assert!(matches!(refused, Err(EditError::NoRecord(_))));
}

#[test]
fn a_raw_and_its_jpeg_are_one_and_the_edit_joins_their_stack() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.NEF", &picture("1")), ("a.jpg", &picture("2"))]);
    let (stack, _) = desk.stack(&photos[0]).unwrap();
    desk.send(&photos);
    desk.put("a_DxO.png", &picture("edited"));
    let report = desk.collect();
    assert_eq!(
        report.collected[0].photo, photos[0],
        "the RAW is what is edited"
    );
    let asset = report.collected[0].asset.unwrap();
    assert_eq!(desk.stack(&asset).unwrap().0, stack);
}
