use capsule_core::crypto::hash::hash_bytes;
use capsule_core::sidecar::StackRole;

use super::super::tests::{Desk, picture};
use super::*;
use crate::import::ImportRecords;
use crate::lifecycle::Unwritable;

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

/// A collect has an import record, so the check takes no collected file for one whose record is lost.
/// One that takes nothing has none.
#[test]
fn what_is_collected_is_in_an_import_record() {
    use crate::import::record::{RecordedOutcome, RunState};

    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    let records = ImportRecords::of(desk.ws.root());
    let before = records.run_ids().unwrap();
    let unnamed = desk
        .ws
        .lost_records(&ImportRecords::of(desk.ws.root()).read())
        .not_in_an_import_record;
    desk.put("a_1.png", &picture("edited"));
    desk.put("a_1.png.dop", b"its edit");
    let folder = desk.folder();
    desk.ws.collect_edits(&folder, true, &|| {}).unwrap();
    assert_eq!(records.run_ids().unwrap(), before, "a dry run writes none");

    let report = desk.collect();
    assert_eq!(report.collected.len(), 2);
    let runs = records.run_ids().unwrap();
    let new: Vec<_> = runs.iter().filter(|id| !before.contains(id)).collect();
    let [run] = new.as_slice() else {
        panic!("one record: {new:?}");
    };
    let run = records.run(**run).unwrap();
    assert_eq!(run.state, RunState::Completed);
    for (file, brought) in run.files.iter().zip(&report.collected) {
        assert_eq!(file.outcome, RecordedOutcome::Imported);
        assert_eq!(file.asset_id, brought.asset);
        assert!(file.path.ends_with(&brought.path), "{:?}", file.path);
    }
    assert_eq!(run.files.len(), 2);
    assert_eq!(
        desk.ws
            .lost_records(&ImportRecords::of(desk.ws.root()).read())
            .not_in_an_import_record,
        unnamed
    );
    desk.is_settled();
    assert_eq!(records.run_ids().unwrap(), runs, "nothing was taken");

    // One that is really gone is still told.
    let gone = desk
        .ws
        .root()
        .join(format!(".library/imports/{}.jsonl", run.run_id));
    std::fs::remove_file(gone).unwrap();
    let lost = desk
        .ws
        .lost_records(&ImportRecords::of(desk.ws.root()).read())
        .not_in_an_import_record;
    assert_eq!(lost.len(), unnamed.len() + 2);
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

/// Issue #2160: an editor finds its settings beside the RAW under the name it gave them, and what it
/// changes there comes back to that photo. The XMP that Capsule wrote beside them is no edit, also
/// where something changed it.
#[test]
fn the_settings_of_a_raw_beside_its_jpeg_keep_their_name_and_come_back() {
    let mut desk = Desk::new();
    let photos = desk.import(&[
        ("a.NEF", &picture("1")),
        ("a.jpg", &picture("2")),
        ("a.NEF.xmp", b"one"),
    ]);
    let sent = desk.send(&photos);
    assert_eq!((sent.renamed.len(), sent.xmp_aside), (0, 1), "{sent:#?}");
    let files = desk.files();
    assert_eq!(files["a.NEF.xmp"], b"one");
    assert!(files.contains_key("a.NEF.capsule.xmp") && files.contains_key("a.jpg.xmp"));
    assert_eq!(desk.send(&photos).written, [""; 0]);
    desk.is_settled();

    desk.put("a.NEF.xmp", b"two");
    let report = desk.collect();
    assert!(report.is_complete(), "{report:#?}");
    assert_eq!(report.collected.len(), 1, "{report:#?}");
    let held = desk.attached(&photos[0]);
    assert_eq!(held.len(), 2);
    assert_eq!(held[0], ("a.NEF.xmp".to_owned(), b"two".to_vec(), true));
    assert_eq!(desk.attached(&photos[1]), []);
    desk.is_settled();

    let before = desk.ws.asset_ids();
    desk.put("a.NEF.capsule.xmp", b"changed");
    let report = desk.collect();
    assert_eq!(report.collected.len(), 0, "{report:#?}");
    assert_eq!(report.unmatched.len(), 1, "{report:#?}");
    assert_eq!(report.unmatched[0].path, "a.NEF.capsule.xmp");
    assert_eq!(desk.ws.asset_ids(), before);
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
    // The record was not written, and one picture not stacked yet. To take it out of the stack would
    // not be the same, since that is what a person does.
    let unstacked = Unwritable::make(&desk.ws, &photo);
    let first = desk.collect();
    unstacked.mend();
    assert_eq!((first.collected.len(), first.failed.len()), (1, 1));
    let picture = first.failed[0].asset.unwrap();
    let assets = desk.ws.asset_ids();
    desk.put(RECORD, &record);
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

/// Stops after a number of files, and keeps what it heard.
struct Until(usize, Vec<Far>);

impl Attend for Until {
    fn settle(&mut self, _: &mut Workspace) {}

    fn between(&mut self, _: &mut Workspace, far: Far) -> ControlFlow<()> {
        self.1.push(far);
        if far.files == self.0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

#[test]
fn a_collect_that_is_stopped_keeps_what_it_has_and_the_next_goes_on() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    let sizes: Vec<u64> = ["x", "yy", "zzz"]
        .map(|salt| {
            desk.put(&format!("a_{salt}.png"), &picture(salt));
            picture(salt).len() as u64
        })
        .into();
    let folder = desk.folder();
    let mut two = Until(2, Vec::new());
    let report = desk
        .ws
        .collect_edits_beside(&folder, false, &mut two)
        .unwrap();
    assert_eq!((report.collected.len(), report.finished), (2, false));
    assert!(!report.is_complete());
    // The XMP is read each time.
    let xmp = desk.files()["a.xmp"].len() as u64;
    let last = Far {
        files: 2,
        total_files: 4,
        bytes: sizes[0] + sizes[1],
        total_bytes: sizes.iter().sum::<u64>() + xmp,
    };
    assert_eq!((two.1.len(), two.1.last()), (3, Some(&last)));
    let rest = desk.collect();
    assert_eq!((rest.collected.len(), rest.already_held), (1, 0));
    assert!(rest.finished);
}

#[test]
fn a_file_of_no_photo_is_named_and_left() {
    let mut desk = Desk::new();
    let photos = desk.import(&[
        ("a.NEF", &picture("1")),
        ("a.jpg", &picture("2")),
        ("b.png", &picture("3")),
    ]);
    desk.send(&photos);
    desk.ws.soft_delete(&photos[2], 30).unwrap();
    // They were a pair when they left, and are two photos now.
    for photo in &photos[..2] {
        desk.ws.set_stack_membership(photo, None).unwrap();
    }
    for name in [
        "other.png",
        "a_1.png",
        "a.NEF_1.png",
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
fn what_was_deleted_for_good_does_not_come_back() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1")), ("a.png.dop", b"one")])[0];
    desk.send(&[photo]);
    desk.put("a_1.png", &picture("edited"));
    let asset = desk.collect().collected[0].asset.unwrap();
    let delete = |desk: &mut Desk, asset: &Uuid| {
        desk.ws.soft_delete(asset, 0).unwrap();
        desk.ws.purge(asset).unwrap();
        assert!(desk.ws.purge_record(asset).is_some());
    };
    delete(&mut desk, &asset);
    for _ in 0..2 {
        let report = desk.collect();
        assert_eq!(report.deleted, ["a_1.png"]);
        assert!(
            report.is_complete() && report.collected.is_empty(),
            "{report:#?}"
        );
    }
    // Also where the file has to be read to see that it is the same.
    desk.put("a_1.png", &picture("edited"));
    let report = desk.collect();
    assert_eq!(
        (report.deleted, report.collected),
        (vec!["a_1.png".to_owned()], vec![])
    );
    // Another picture under the name is a new one.
    desk.put("a_1.png", &picture("made again"));
    let again = desk.collect().collected[0].asset.unwrap();
    assert_eq!(desk.original(&again), picture("made again"));

    delete(&mut desk, &again);

    // Every kind of file that can come back, deleted one after the other, and all of them stay away.
    let pair = desk.import(&[("b.NEF", &picture("raw")), ("b.jpg", &picture("jpeg"))]);
    desk.send(&pair);
    desk.put("a.png", &picture("changed"));
    desk.put("a_2.png", &picture("a second result"));
    desk.put("a_2.png.dop", b"of the result");
    desk.put("a.png.dop", b"two");
    desk.put("b_1.png", &picture("of the pair"));
    desk.put("b.jpg", &picture("a changed half"));
    let report = desk.collect();
    let mut gone: std::collections::BTreeSet<String> = report.deleted.into_iter().collect();
    assert_eq!(gone.iter().collect::<Vec<_>>(), ["a_1.png"]);
    let of = |path: &str| {
        let file = report.collected.iter().find(|file| file.path == path);
        file.and_then(|file| file.asset).expect(path)
    };
    // The sidecar of a result goes with it, so it is deleted first.
    let came = [
        "a.png",
        "a_2.png.dop",
        "a_2.png",
        "a.png.dop",
        "b_1.png",
        "b.jpg",
    ];
    assert_eq!(report.collected.len(), came.len());
    for path in came {
        delete(&mut desk, &of(path));
        gone.insert(path.to_owned());
        // The second time from the record that the first wrote, the third where the file is read.
        for reads in [false, false, true] {
            if reads {
                let file = desk.folder().join(path);
                let bytes = std::fs::read(&file).unwrap();
                std::fs::remove_file(&file).unwrap();
                desk.put(path, &bytes);
            }
            let assets = desk.ws.asset_ids();
            let report = desk.collect();
            let deleted: std::collections::BTreeSet<String> =
                report.deleted.iter().cloned().collect();
            assert_eq!(deleted, gone, "{path}");
            assert!(
                report.is_complete() && report.collected.is_empty(),
                "{path}: {report:#?}"
            );
            assert_eq!(desk.ws.asset_ids(), assets, "{path}");
        }
    }
    // Changed once more it is new, and as it was sent it is the photo.
    desk.put("a.png", &picture("changed again"));
    let report = desk.collect();
    assert_eq!(report.collected[0].kind, Kind::ChangedPhoto);
    delete(&mut desk, &report.collected[0].asset.unwrap());
    desk.put("a.png", &picture("1"));
    let report = desk.collect();
    assert!(report.collected.is_empty() && !report.deleted.contains(&"a.png".to_owned()));

    // With its photo a sidecar goes too, and what was made of the photo stays.
    desk.put("a_3.png", &picture("a third result"));
    desk.collect();
    let kept = gone;
    delete(&mut desk, &photo);
    let assets = desk.ws.asset_ids();
    for _ in 0..2 {
        let report = desk.collect();
        let deleted: std::collections::BTreeSet<String> = report.deleted.iter().cloned().collect();
        let with_photo = ["a.png", "a.png.dop", "a.xmp"].map(str::to_owned);
        assert_eq!(deleted, kept.iter().cloned().chain(with_photo).collect());
        assert!(
            report.is_complete() && report.collected.is_empty(),
            "{report:#?}"
        );
        // The third result, the RAW and the XMP of the pair.
        assert_eq!(report.unchanged, 4, "{report:#?}");
    }
    assert_eq!(desk.ws.asset_ids(), assets);
}

/// Its files are in the library although the index refused its row, so the next collect in the same
/// session finishes it and stores nothing twice.
#[test]
fn a_collected_file_whose_row_was_refused_is_not_stored_twice() {
    use crate::import::record::tests::{allow_rows, refuse_rows};

    for is_mended in [true, false] {
        let mut desk = Desk::new();
        let photo = desk.import(&[("a.png", &picture("1")), ("a.png.dop", b"one")])[0];
        desk.send(&[photo]);
        desk.put("a.png", &picture("changed"));
        desk.put("a_1.png", &picture("edited"));
        desk.put("a_2.png", &picture("edited"));
        desk.put("a.png.dop", b"two");
        let before = desk.ws.asset_ids().len();
        refuse_rows(&desk.ws);
        let report = desk.collect();
        assert!(!report.is_complete(), "{report:#?}");
        let held = desk.ws.asset_ids();
        assert_eq!(held.len(), before + 3, "{report:#?}");

        if is_mended {
            allow_rows(&desk.ws);
        }
        let report = desk.collect();
        assert!(report.collected.is_empty(), "{report:#?}");
        assert_eq!(desk.ws.asset_ids(), held, "mended: {is_mended}");
        if !is_mended {
            allow_rows(&desk.ws);
            desk.collect();
        }
        desk.is_settled();
        assert_eq!(desk.ws.asset_ids(), held, "mended: {is_mended}");
        assert_eq!(desk.ws.db().asset_ids().unwrap().len(), held.len());
        let stack = desk.stack(&photo).expect("a stack").0;
        let members = held
            .iter()
            .filter(|id| desk.stack(id).is_some_and(|of| of.0 == stack));
        assert_eq!(
            members.count(),
            3,
            "the photo, what it came back as and the result"
        );
    }
}

/// A photo that was sent, whose edit came back while the stack of the two could not be written. With
/// `held`, the library had the edit before. `name` is that of a new picture or of the photo itself.
fn with_an_edit_apart(name: &str, held: bool) -> (Desk, Uuid, Uuid) {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    if held {
        desk.import(&[("elsewhere.png", &picture("edited"))]);
    }
    let before = desk.ws.asset_ids().len();
    desk.send(&[photo]);
    desk.put(name, &picture("edited"));
    desk.put(&format!("{name}.dop"), b"its sidecar");
    let broken = Unwritable::make(&desk.ws, &photo);
    let mut assets = Vec::new();
    for turn in 0..2 {
        let report = desk.collect();
        assert!(!report.is_complete(), "{report:#?}");
        let [apart] = &report.failed[..] else {
            panic!("{report:#?}");
        };
        assert_eq!(apart.path, name);
        assert!(apart.reason.contains("os error"), "{}", apart.reason);
        assert!(report.collected.iter().all(|file| file.path != name));
        let record = Record::read(&desk.folder()).unwrap().unwrap();
        let edited = hash_bytes(&picture("edited")).to_hex();
        let is_noted = record.files.values().any(|filed| filed.sha256 == edited);
        assert!(!is_noted, "it does not count as collected");
        assert_eq!(report.already_held, 0, "{report:#?}");
        assert_eq!(desk.stack(&photo), None);
        let new = usize::from(!held) + 1;
        assert_eq!(desk.ws.asset_ids().len(), before + new, "turn {turn}");
        assets.push(apart.asset.unwrap());
    }
    assert_eq!(assets[0], assets[1]);
    broken.mend();
    (desk, photo, assets[0])
}

const CAME_BACK: [(&str, bool); 4] = [
    ("a_1.png", false),
    ("a_1.png", true),
    ("a.png", false),
    ("a.png", true),
];

/// The library refused the record that stacks an edit. That is told, and the next collect makes good
/// for it and stores nothing twice (#2089).
#[test]
fn an_edit_that_could_not_be_stacked_is_told_of_and_stacked_by_the_next_collect() {
    for (name, held) in CAME_BACK {
        let (mut desk, photo, edit) = with_an_edit_apart(name, held);
        let of = if name == "a.png" { photo } else { edit };
        assert_eq!(desk.attached(&of).len(), 1, "{name}: its sidecar found it");
        let assets = desk.ws.asset_ids();
        let report = desk.collect();
        assert!(report.is_complete(), "{report:#?}");
        assert_eq!((report.collected.len(), report.already_held), (0, 1));
        let stack = desk.stack(&photo).expect("a stack").0;
        assert_eq!(desk.stack(&edit), Some((stack, StackRole::Member)));
        assert_eq!(desk.stack(&photo), Some((stack, StackRole::Primary)));
        assert_eq!(desk.ws.asset_ids(), assets, "nothing is stored twice");
        desk.is_settled();
        // One import record names it, so the check has no note on it.
        let records = crate::import::ImportRecords::of(desk.ws.root());
        let runs = records.run_ids().unwrap().into_iter();
        let files = runs.flat_map(|run| records.run(run).unwrap().files);
        let named = files.filter(|file| file.asset_id == Some(edit)).count();
        let lost = desk
            .ws
            .lost_records(&ImportRecords::of(desk.ws.root()).read())
            .not_in_an_import_record;
        let is_lost = lost.contains(&edit);
        assert_eq!((named, is_lost), (1, false), "{name}, held: {held}");
    }
}

/// Up to #2089 the record named such an edit as collected.
#[test]
fn an_edit_that_an_earlier_version_noted_without_its_stack_is_stacked() {
    for (name, held) in CAME_BACK {
        for names_the_edit in [true, false] {
            let (mut desk, photo, edit) = with_an_edit_apart(name, held);
            let mut record = Record::read(&desk.folder()).unwrap().unwrap();
            let is_photo = name == "a.png";
            let file = std::fs::symlink_metadata(desk.folder().join(name)).unwrap();
            let filed = Filed {
                asset: if is_photo { photo } else { edit },
                what: if is_photo { What::Photo } else { What::Result },
                sha256: desk.sidecar(&edit).hash.to_hex(),
                seen: Some(Seen::of(&file)),
                came_back: (is_photo && names_the_edit).then_some(edit),
            };
            record.files.insert(name.to_owned(), filed);
            record.write(&desk.folder()).unwrap();

            let assets = desk.ws.asset_ids();
            let folder = desk.folder();
            let would = desk.ws.collect_edits(&folder, true, &|| {}).unwrap();
            assert_eq!(would.already_held, 1, "{would:#?}");
            assert_eq!(desk.stack(&edit), None, "a dry run writes nothing");

            let broken = Unwritable::make(&desk.ws, &photo);
            let report = desk.collect();
            assert_eq!(report.failed.len(), 1, "{report:#?}");
            assert_eq!(report.failed[0].asset, Some(edit));
            broken.mend();

            let report = desk.collect();
            assert!(report.is_complete(), "{report:#?}");
            assert_eq!((report.collected.len(), report.already_held), (0, 1));
            assert!(desk.ws.stack_of(&edit).is_some());
            assert_eq!(desk.ws.stack_of(&edit), desk.ws.stack_of(&photo));
            assert_eq!(desk.ws.asset_ids(), assets);
            desk.is_settled();
        }
    }
}

/// What a person took apart stays so, also where the record of the folder does not know the edit.
#[test]
fn an_edit_that_was_taken_out_of_the_stack_stays_out() {
    for (name, _) in CAME_BACK {
        for takes_out_the_photo in [false, true] {
            let mut desk = Desk::new();
            let photo = desk.import(&[("a.png", &picture("1"))])[0];
            desk.send(&[photo]);
            let as_sent = Record::read(&desk.folder()).unwrap().unwrap();
            desk.put(name, &picture("edited"));
            let edit = desk.collect().collected[0].asset.unwrap();
            assert!(desk.stack(&edit).is_some());
            let out = if takes_out_the_photo { photo } else { edit };
            desk.ws.set_stack_membership(&out, None).unwrap();
            let is = (desk.stack(&photo), desk.stack(&edit));

            desk.is_settled();
            as_sent.write(&desk.folder()).unwrap();
            let report = desk.collect();
            assert!(report.is_complete(), "{report:#?}");
            assert_eq!((desk.stack(&photo), desk.stack(&edit)), is, "{name}");
            desk.is_settled();
        }
    }
}

/// Two photos of two albums came back with the same bytes, and the index has a row for neither.
#[test]
fn what_two_albums_got_without_a_row_is_stored_twice_in_neither() {
    use crate::import::record::tests::{allow_rows, refuse_rows};

    let mut desk = Desk::new();
    let one = desk.import(&[("a.png", &picture("1"))])[0];
    let moved = desk.import(&[("b.png", &picture("2"))])[0];
    let album = desk.ws.create_album("Trip").unwrap();
    let other = desk.ws.move_to_album(&moved, album).unwrap().asset_id;
    let before = desk.ws.asset_ids().len();
    desk.send(&[one, other]);
    desk.put("a_1.png", &picture("edited"));
    desk.put("b_1.png", &picture("edited"));
    refuse_rows(&desk.ws);
    let report = desk.collect();
    let held = desk.ws.asset_ids();
    assert_eq!(held.len(), before + 2, "{report:#?}");
    desk.collect();
    assert_eq!(desk.ws.asset_ids(), held, "the index still refuses them");
    allow_rows(&desk.ws);
    desk.collect();
    desk.is_settled();
    assert_eq!(desk.ws.asset_ids(), held);
    assert_eq!(desk.ws.db().asset_ids().unwrap().len(), held.len());
}

#[test]
fn a_result_of_a_pair_that_is_not_in_this_library_has_no_photo_here() {
    let mut desk = Desk::new();
    let backup = desk.root.path().join("old");
    copy(&desk.root.path().join("library"), &backup);
    let pair = desk.import(&[("a.NEF", &picture("1")), ("a.jpg", &picture("2"))]);
    desk.send(&pair);
    desk.put("a_1.png", &picture("edited"));
    desk.ws = crate::lifecycle::reopen_fast(&backup);
    let report = desk.collect();
    let gone = Unmatched {
        path: "a_1.png".to_owned(),
        reason: UnmatchedReason::PhotoGone,
    };
    assert!(report.unmatched.contains(&gone), "{report:#?}");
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

/// Copy the folder `from`, with all it holds, to `to`.
fn copy(from: &Path, to: &Path) {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry.unwrap();
        let to = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(to).unwrap();
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[test]
fn an_older_library_that_was_restored_gets_what_it_does_not_have() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.NEF", &picture("1")), ("a.NEF.dop", b"one")])[0];
    let (library, backup) = (
        desk.root.path().join("library"),
        desk.root.path().join("old"),
    );
    copy(&library, &backup);
    let later = desk.import(&[("b.png", &picture("2"))])[0];
    desk.send(&[photo, later]);
    desk.put("a_DxO.png", &picture("edited"));
    desk.put("a.NEF.dop", b"two");
    desk.put("a.NEF", &picture("painted over"));
    assert_eq!(desk.collect().collected.len(), 3);
    desk.is_settled();

    desk.ws = crate::lifecycle::reopen_fast(&backup);
    let report = desk.collect();
    let taken: Vec<_> = report
        .collected
        .iter()
        .map(|file| (file.path.as_str(), file.kind))
        .collect();
    assert_eq!(
        taken,
        [
            ("a.NEF", Kind::ChangedPhoto),
            ("a_DxO.png", Kind::Picture),
            ("a.NEF.dop", Kind::Attached),
        ]
    );
    assert_eq!(desk.attached(&photo)[0].1, b"two");
    // This one was imported after the backup, so nothing of it counts as done.
    let left: Vec<_> = report
        .unmatched
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(left, ["b.png", "b.xmp"]);
    assert_eq!(report.unmatched[0].reason, UnmatchedReason::PhotoGone);
    desk.is_settled();
}

#[test]
fn a_file_that_was_detached_is_not_said_to_be_attached() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.NEF", &picture("1")), ("a.NEF.dop", b"one")])[0];
    desk.send(&[photo]);
    let file = desk.ws.attached_files(&photo)[0].asset_id;
    desk.ws.set_attachment(&file, None).unwrap();
    assert_eq!(desk.collect().collected[0].kind, Kind::Attached);
    assert_eq!(desk.attached(&photo).len(), 1);
    desk.is_settled();
}

#[test]
fn the_edit_of_one_photo_never_goes_to_another_with_its_stem() {
    let mut desk = Desk::new();
    let raw = desk.import(&[("IMG_1.NEF", &picture("a raw"))])[0];
    let other = desk.import(&[("IMG_1.JPG", &picture("another photo"))])[0];
    desk.send(&[raw, other]);
    // As a folder of an earlier version, which gave both the one stem.
    let mut record = Record::read(&desk.folder()).unwrap().unwrap();
    let is_other = |filed: &Filed| filed.asset == other && filed.what == What::Photo;
    let named = record.files.iter().find(|(_, filed)| is_other(filed));
    let (path, filed) = named.map(|(p, f)| (p.clone(), f.clone())).unwrap();
    assert_eq!(path, "IMG_1 (2).JPG");
    desk.put("IMG_1 (2)_DxO.png", &picture("of the other"));
    assert_eq!(desk.collect().collected[0].photo, other);

    record.files.remove(&path);
    record.files.insert("IMG_1.JPG".to_owned(), filed);
    record.write(&desk.folder()).unwrap();
    std::fs::remove_file(desk.folder().join("IMG_1 (2)_DxO.png")).unwrap();
    desk.put("IMG_1_DxO.png", &picture("of either"));
    desk.put("IMG_1.JPG_DxO.png", &picture("of the other again"));
    let report = desk.collect();
    assert_eq!(report.collected.len(), 1);
    assert_eq!(report.collected[0].photo, other);
    let several = Unmatched {
        path: "IMG_1_DxO.png".to_owned(),
        reason: UnmatchedReason::SeveralPhotos,
    };
    assert!(report.unmatched.contains(&several), "{report:#?}");
}

#[test]
fn two_names_that_differ_in_case_alone_are_two_files() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.put("A.png", &picture("2"));
    if desk.files().len() < 3 {
        // This file system has one name for the two.
        return;
    }
    let report = desk.collect();
    assert_eq!(report.collected.len(), 1);
    let brought = &report.collected[0];
    assert_eq!(
        (brought.path.as_str(), brought.kind),
        ("A.png", Kind::Picture)
    );
    desk.is_settled();
    // The two each have their sidecar.
    let other = brought.asset.unwrap();
    desk.put("A.png.dop", b"of the other");
    desk.put("a.png.dop", b"of the photo");
    assert!(desk.collect().is_complete());
    assert_eq!(desk.attached(&other)[0].1, b"of the other");
    assert_eq!(desk.attached(&photo)[0].1, b"of the photo");

    // Where the folder has only one of them, another computer spelled it.
    let folder = desk.folder();
    std::fs::remove_file(folder.join("A.png")).unwrap();
    std::fs::rename(folder.join("a.png"), folder.join("a.PNG")).unwrap();
    let report = desk.collect();
    assert!(
        report.collected.is_empty() && report.is_complete(),
        "{report:#?}"
    );
}

#[test]
fn an_empty_file_and_one_with_a_temporary_name_wait() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1")), ("a.png.dop", b"one")])[0];
    desk.send(&[photo]);
    let names = [
        "a.png.cos",
        "a.png.dop",
        "a_1.png.crdownload",
        "a_1.png.part",
        "a_1.png.partial",
        "a_1.png.tmp",
        "a_1.png~",
    ];
    for name in names {
        let bytes = if name.ends_with("cos") || name.ends_with("dop") {
            Vec::new()
        } else {
            picture(name)
        };
        desk.put(name, &bytes);
    }
    let report = desk.collect();
    assert!(
        report.collected.is_empty() && report.unmatched.is_empty(),
        "{report:#?}"
    );
    let mut waiting = report.unfinished;
    waiting.sort_unstable();
    assert_eq!(waiting, names);
}

#[test]
fn an_edit_is_hidden_from_its_first_record_on() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    desk.ws.set_hidden(&photo, true).unwrap();
    desk.put("a_1.png", &picture("edited"));
    let asset = desk.collect().collected[0].asset.unwrap();
    let hidden = desk.sidecar(&asset).hidden.clone();
    assert_eq!(hidden.get(), Some(&true));
    // The create and the stack, and none that hides it later.
    let records = desk.ws.asset(&asset).unwrap().chain.records().len();
    assert_eq!(records, 2);
}

#[cfg(unix)]
#[test]
fn a_link_is_named_and_not_followed() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.png", &picture("1"))])[0];
    desk.send(&[photo]);
    let elsewhere = desk.root.path().join("elsewhere.png");
    std::fs::write(&elsewhere, picture("edited")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, desk.folder().join("a_1.png")).unwrap();
    let report = desk.collect();
    let left = Unmatched {
        path: "a_1.png".to_owned(),
        reason: UnmatchedReason::NotAFile,
    };
    assert_eq!(
        (report.unmatched.as_slice(), report.collected.len()),
        (&[left][..], 0)
    );
}
