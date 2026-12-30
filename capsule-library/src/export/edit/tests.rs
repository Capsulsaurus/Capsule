use std::collections::BTreeMap;

use capsule_core::sidecar::SidecarV1;
use tempfile::TempDir;

use super::*;
use crate::export::OriginalsHere;
use crate::import::{
    CancellationToken, Exclusions, ForeignExports, ImportConfig, execute, plan, scan_paths,
    scan_paths_with_records,
};
use crate::lifecycle::fast_workspace;
use crate::places::Languages;

/// A PNG that ends where it should and holds `salt`. It does not decode, which an import takes.
pub(super) fn picture(salt: &str) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(u32::try_from(salt.len()).unwrap().to_be_bytes());
    bytes.extend(b"tEXt");
    bytes.extend(salt.as_bytes());
    bytes.extend(b"....\0\0\0\0IEND....");
    bytes
}

/// A library, and beside it an edit folder.
pub(super) struct Desk {
    pub(super) ws: Workspace,
    pub(super) root: TempDir,
    sources: usize,
}

impl Desk {
    pub(super) fn new() -> Self {
        let root = TempDir::new().unwrap();
        fs::create_dir(root.path().join("library")).unwrap();
        let mut ws = fast_workspace(&root.path().join("library"));
        let default = ws.default_album_id();
        ws.create_album_with_id(default, "Imports").unwrap();
        Self {
            ws,
            root,
            sources: 0,
        }
    }

    pub(super) fn folder(&self) -> PathBuf {
        self.root.path().join("edit")
    }

    /// Import `files` from one folder, as an import of the user's does, and return their assets.
    pub(super) fn import(&mut self, files: &[(&str, &[u8])]) -> Vec<Uuid> {
        self.sources += 1;
        let source = self.root.path().join(format!("source-{}", self.sources));
        fs::create_dir(&source).unwrap();
        for (name, bytes) in files {
            fs::write(source.join(name), bytes).unwrap();
        }
        let before = self.ws.asset_ids();
        let found = scan_paths(&[source]).unwrap();
        let config = ImportConfig::default();
        let planned = plan(&found, self.ws.db(), &config).unwrap();
        let summary = execute(
            &planned,
            &mut self.ws,
            &config,
            |_| {},
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(summary.imported_count(), files.len(), "{summary:#?}");
        let ids = files.iter().map(|(name, _)| {
            let is_new = |id: &&Uuid| !before.contains(id) && self.name(id) == *name;
            *self.ws.asset_ids().iter().find(is_new).unwrap()
        });
        ids.collect()
    }

    pub(super) fn sidecar(&self, asset: &Uuid) -> &SidecarV1 {
        &self.ws.asset(asset).unwrap().sidecar
    }

    pub(super) fn name(&self, asset: &Uuid) -> &str {
        self.sidecar(asset).original_filename.as_deref().unwrap()
    }

    pub(super) fn order(photos: &[Uuid]) -> Order {
        Order {
            selection: Selection::Assets(photos.to_vec()),
            include_hidden: false,
            dry_run: false,
        }
    }

    pub(super) fn try_send(&self, order: Order) -> Result<Sent, EditError> {
        let languages = Languages::new(["en"]).unwrap();
        let places = Places {
            finder: &(),
            languages: &languages,
        };
        self.ws.send_to_edit(
            order,
            &self.folder(),
            places,
            &mut OriginalsHere,
            &mut |_| ControlFlow::Continue(()),
        )
    }

    pub(super) fn send(&self, photos: &[Uuid]) -> Sent {
        self.try_send(Self::order(photos)).unwrap()
    }

    pub(super) fn put(&self, name: &str, bytes: &[u8]) {
        let path = self.folder().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// Every file of the folder but the record.
    pub(super) fn files(&self) -> BTreeMap<String, Vec<u8>> {
        let files = fs::read_dir(self.folder()).unwrap().map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read(entry.path()).unwrap_or_default())
        });
        files.filter(|(name, _)| name != RECORD).collect()
    }
}

fn names(files: &BTreeMap<String, Vec<u8>>) -> Vec<&str> {
    files.keys().map(String::as_str).collect()
}

#[test]
fn photos_leave_under_their_own_names_with_their_files_and_an_xmp() {
    let mut desk = Desk::new();
    let (raw, twin) = (picture("raw"), picture("twin"));
    let first = desk.import(&[("IMG_1.NEF", &raw), ("IMG_1.NEF.dop", b"settings")]);
    let second = desk.import(&[("IMG_1.NEF", &twin), ("IMG_1.NEF.dop", b"others")]);
    let sent = desk.send(&[first[0], second[0]]);
    assert!(sent.is_complete());
    assert_eq!(sent.renamed.len(), 2, "{:?}", sent.renamed);
    let files = desk.files();
    assert_eq!(
        names(&files),
        [
            "IMG_1 (2).NEF",
            "IMG_1 (2).NEF.dop",
            "IMG_1 (2).xmp",
            "IMG_1.NEF",
            "IMG_1.NEF.dop",
            "IMG_1.xmp"
        ]
    );
    assert_eq!(files["IMG_1.NEF"], raw);
    assert_eq!(files["IMG_1 (2).NEF"], twin);
    assert_eq!(files["IMG_1 (2).NEF.dop"], b"others");
    assert_eq!(sent.written.len(), 6);
}

#[test]
fn sending_again_writes_nothing_and_more_photos_get_names_that_are_free() {
    let mut desk = Desk::new();
    let first = desk.import(&[("a.png", &picture("1"))])[0];
    let second = desk.import(&[("a.png", &picture("2"))])[0];
    desk.send(&[first]);
    // The user's own, which only the folder knows.
    desk.put("a (2).png", b"mine");
    let before = desk.files();
    let again = desk.send(&[first]);
    assert_eq!((again.written.len(), again.already_there), (0, 1));
    assert_eq!(desk.files(), before);

    let more = desk.send(&[first, second]);
    assert_eq!(more.written, ["a (3).png", "a (3).xmp"]);
    let after = desk.files();
    for (name, bytes) in before {
        assert_eq!(after[&name], bytes, "{name}");
    }
}

#[test]
fn a_send_that_was_cut_off_is_finished_by_the_same_command() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1")), ("b.png", &picture("2"))]);
    let languages = Languages::new(["en"]).unwrap();
    let mut heard = 0;
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let stopped = desk
        .ws
        .send_to_edit(
            Desk::order(&photos),
            &desk.folder(),
            places,
            &mut OriginalsHere,
            &mut |event| {
                heard += usize::from(matches!(event, Event::EntryFinished { .. }));
                if heard < 2 {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            },
        )
        .unwrap();
    assert!(!stopped.finished && !stopped.is_complete());
    assert_eq!(desk.files().len(), 2);
    let rest = desk.send(&photos);
    assert_eq!(rest.written.len(), 2);
    assert_eq!(names(&desk.files()), ["a.png", "a.xmp", "b.png", "b.xmp"]);
}

/// Gives a photo a star when the first file is written, and only then.
struct Star(Option<Uuid>);

impl Interlude for Star {
    fn waiting(&mut self) -> bool {
        self.0.is_some()
    }

    fn serve(&mut self, ws: &mut Workspace) {
        let photo = self.0.take().unwrap();
        ws.set_rating(&photo, 5).unwrap();
    }
}

#[test]
fn a_photo_that_changes_during_a_send_leaves_as_it_is_then() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let folder = desk.folder();
    // Cut off right after the XMP is there, before the last word on the record.
    let mut noted = None;
    let sent = desk.ws.send_to_edit_beside(
        Desk::order(&photos),
        &folder,
        places,
        &mut OriginalsHere,
        &mut |event| {
            if let Event::EntryFinished { path: "a.xmp", .. } = event {
                noted = Record::read(&folder).unwrap();
            }
            ControlFlow::Continue(())
        },
        &mut Star(Some(photos[0])),
    );
    assert!(sent.unwrap().is_complete());
    let xmp = &desk.files()["a.xmp"];
    assert!(String::from_utf8_lossy(xmp).contains("Rating"));
    let written = capsule_core::crypto::hash::hash_bytes(xmp).to_hex();
    assert_eq!(noted.unwrap().files["a.xmp"].sha256, written);
}

#[test]
fn a_photo_is_out_until_its_picture_or_a_change_of_it_came_back() {
    let mut desk = Desk::new();
    let files = ["a", "b", "c", "d"].map(|name| (format!("{name}.png"), picture(name)));
    let files = files
        .each_ref()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()));
    let photos = desk.import(&files);
    desk.send(&photos);
    let folder = desk.folder();
    let out = |desk: &Desk| -> BTreeSet<Uuid> {
        desk.ws
            .out_for_editing(&folder)
            .unwrap()
            .into_iter()
            .collect()
    };
    assert_eq!(out(&desk), photos.iter().copied().collect());
    desk.put("a_DxO.png", &picture("edited"));
    desk.put("b.png", &picture("painted over"));
    assert!(
        desk.ws
            .collect_edits(&folder, false, &|| {})
            .unwrap()
            .is_complete()
    );
    desk.ws.soft_delete(&photos[2], 30).unwrap();
    assert_eq!(out(&desk), BTreeSet::from([photos[3]]));
    let none = desk.ws.out_for_editing(&folder.with_file_name("none"));
    assert!(matches!(none, Err(EditError::NoRecord(_))));
}

#[test]
fn photos_that_are_no_pair_get_names_that_differ_before_the_ending() {
    let mut desk = Desk::new();
    let raw = desk.import(&[("IMG_1.NEF", &picture("a raw"))])[0];
    let other = desk.import(&[("IMG_1.JPG", &picture("another photo"))])[0];
    let pair = desk.import(&[("b.NEF", &picture("b")), ("b.JPG", &picture("of b"))]);
    desk.send(&[raw]);
    desk.put("IMG_3_DxO.jpg", b"a result");
    let third = desk.import(&[("IMG_3_DxO.NEF", &picture("3"))])[0];
    desk.send(&[other, pair[0], pair[1], third]);
    let files = desk.files();
    let mut photos = names(&files);
    photos.retain(|name| Path::new(name).extension() != Some("xmp".as_ref()));
    assert_eq!(
        photos,
        [
            "IMG_1 (2).JPG",
            "IMG_1.NEF",
            "IMG_3_DxO (2).NEF",
            "IMG_3_DxO.jpg",
            "b.JPG",
            "b.NEF"
        ]
    );
}

#[test]
fn a_file_attached_since_the_first_send_is_sent_and_one_that_differs_is_named() {
    let mut desk = Desk::new();
    let photo = desk.import(&[("a.NEF", &picture("1"))])[0];
    let twin = desk.import(&[("a.NEF", &picture("2"))])[0];
    desk.send(&[photo, twin]);
    let attach = |desk: &mut Desk, photo: Uuid, name: &str, bytes: &[u8]| {
        let file = desk.import(&[(name, bytes)])[0];
        desk.ws.set_attachment(&file, Some(photo)).unwrap();
    };
    attach(&mut desk, photo, "a.NEF.dop", b"one");
    attach(&mut desk, twin, "a.NEF.dop", b"of the twin");
    attach(&mut desk, photo, "a.cos", b"cos");
    // The program was quicker with this one.
    desk.put("a.cos", b"its own");
    let sent = desk.send(&[photo, twin]);
    assert_eq!(sent.written, ["a (2).NEF.dop", "a.NEF.dop"]);
    assert_eq!(sent.differing, ["a.cos"]);
    let files = desk.files();
    assert_eq!(files["a.NEF.dop"], b"one");
    assert_eq!(files["a (2).NEF.dop"], b"of the twin");
    assert_eq!(files["a.cos"], b"its own");

    // A newer version does not replace the older one there, and stands in for it once it is gone.
    attach(&mut desk, photo, "a.NEF.dop", b"two");
    let sent = desk.send(&[photo]);
    assert!(sent.written.is_empty(), "{sent:#?}");
    assert_eq!(sent.differing, ["a.NEF.dop", "a.cos"]);
    assert_eq!(desk.files()["a.NEF.dop"], b"one");
    fs::remove_file(desk.folder().join("a.NEF.dop")).unwrap();
    assert_eq!(desk.send(&[photo]).written, ["a.NEF.dop"]);
    assert_eq!(desk.files()["a.NEF.dop"], b"two");
    assert_eq!(desk.send(&[photo]).differing, ["a.cos"]);
}

#[cfg(unix)]
#[test]
fn a_link_under_the_name_of_the_records_temporary_is_not_followed() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    let precious = desk.root.path().join("precious");
    fs::write(&precious, b"mine").unwrap();
    fs::create_dir(desk.folder()).unwrap();
    std::os::unix::fs::symlink(&precious, desk.folder().join(RECORD_TEMPORARY)).unwrap();
    assert!(desk.send(&photos).is_complete());
    assert_eq!(fs::read(&precious).unwrap(), b"mine");
    let record = desk.folder().join(RECORD).symlink_metadata().unwrap();
    assert!(record.is_file());
}

#[test]
fn a_dry_run_names_the_files_and_writes_none() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    let dry_run = Order {
        dry_run: true,
        ..Desk::order(&photos)
    };
    let sent = desk.try_send(dry_run).unwrap();
    assert_eq!(sent.written, ["a.png", "a.xmp"]);
    assert!(!desk.folder().exists());
}

#[test]
fn a_folder_with_other_files_and_one_in_the_library_are_refused() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    desk.put(".DS_Store", b"of the Finder");
    desk.put("mine.txt", b"mine");
    let refused = desk.try_send(Desk::order(&photos));
    assert!(matches!(refused, Err(EditError::Occupied(path)) if path.ends_with("mine.txt")));
    fs::remove_file(desk.folder().join("mine.txt")).unwrap();
    assert!(
        desk.send(&photos).is_complete(),
        "what a system writes is no file of the user's"
    );

    let within = desk.ws.root().join("media").join("edit");
    assert!(matches!(
        desk.ws.check_outside(&within),
        Err(EditError::InLibrary(_))
    ));
}

#[test]
fn a_hidden_photo_leaves_only_when_that_is_asked_for() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    desk.ws.set_hidden(&photos[0], true).unwrap();
    let refused = desk.send(&photos);
    assert_eq!((refused.refused.len(), refused.written.len()), (1, 0));
    let hidden = Order {
        include_hidden: true,
        ..Desk::order(&photos)
    };
    assert_eq!(desk.try_send(hidden).unwrap().written.len(), 2);
}

#[test]
fn a_record_is_never_a_way_out_of_the_folder() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    desk.send(&photos);
    let mut record = Record::read(&desk.folder()).unwrap().unwrap();
    let filed = record.files["a.png"].clone();
    for path in ["../out.png", "/out.png", "..", "a\\b.png"] {
        record.files.insert(path.to_owned(), filed.clone());
    }
    record.write(&desk.folder()).unwrap();
    assert!(desk.send(&photos).written.is_empty());
    assert!(!desk.root.path().join("out.png").exists());
}

#[test]
fn a_record_of_a_later_version_is_refused_and_left() {
    let desk = Desk::new();
    let later = br#"{"format": "capsule-edit-folder/v2", "files": 3}"#;
    desk.put(RECORD, later);
    let refused = desk.try_send(Desk::order(&[]));
    assert!(matches!(refused, Err(EditError::BadRecord(why)) if why.contains("/v2")));
    assert_eq!(fs::read(desk.folder().join(RECORD)).unwrap(), later);
}

#[test]
fn an_import_of_the_folder_leaves_the_record_out() {
    let mut desk = Desk::new();
    let photos = desk.import(&[("a.png", &picture("1"))]);
    desk.send(&photos);
    let (found, _) = scan_paths_with_records(
        &[desk.folder()],
        &Exclusions::default(),
        ForeignExports::Refuse,
    )
    .unwrap();
    let paths: Vec<_> = found
        .candidates
        .iter()
        .flat_map(|one| &one.source_paths)
        .collect();
    assert!(
        paths.iter().all(|path| !path.ends_with(RECORD)),
        "{paths:?}"
    );
    assert!(paths.iter().any(|path| path.ends_with("a.png")));
}
