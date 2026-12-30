use std::fs;
use std::path::Path;

use capsule_core::crypto::keys::MasterKey;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::sidecar::sidecar_v1::CullFlag;
use jiff::SignedDuration;
use tempfile::TempDir;

use super::*;
use crate::export::{Container, ExportOptions, OriginalsHere, Selection};
use crate::import::exclude::Exclusions;
use crate::import::scanner::scan_with_records;
use crate::import::{
    CancellationToken, ImportConfig, ImportExecutionSummary, ImportOutcome, execute, plan,
};
use crate::lifecycle::organize::{BulkVerb, CullSelection};
use crate::lifecycle::{FAST_PARAMS, Places, SearchScope, fast_workspace};
use crate::places::Languages;

/// A library, and a folder to import into it.
struct Fixture {
    ws: Workspace,
    src: TempDir,
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let (root, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = fast_workspace(root.path());
        let default = ws.default_album_id();
        ws.create_album_with_id(default, "Imports").unwrap();
        Self { ws, src, root }
    }

    /// A library that has imported `files`, each of which holds its own name.
    fn with(files: &[&str]) -> Self {
        let mut made = Self::new();
        for name in files {
            made.write(name, name);
        }
        made.import();
        made
    }

    fn write(&self, name: &str, bytes: &str) {
        let path = self.src.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn import(&mut self) -> ImportExecutionSummary {
        import(&mut self.ws, self.src.path())
    }

    /// The live asset whose bytes are `bytes`.
    fn holding(&self, bytes: &str) -> Uuid {
        let found = self.all_holding(bytes);
        assert_eq!(found.len(), 1, "{bytes}: {found:?}");
        found[0]
    }

    fn all_holding(&self, bytes: &str) -> Vec<Uuid> {
        let digest = hash_bytes(bytes.as_bytes());
        let mut ids = self.ws.asset_ids();
        ids.retain(|id| {
            self.ws.asset(id).unwrap().sidecar.hash == digest && !self.ws.is_trashed(id)
        });
        ids
    }

    /// The bytes of what the timeline shows, sorted.
    fn shown(&self) -> Vec<String> {
        let rows = self.ws.db().query_timeline(0, 100).unwrap();
        let mut shown: Vec<String> = rows
            .iter()
            .map(|row| {
                let id: Uuid = row.uuid.parse().unwrap();
                fs::read_to_string(self.ws.original_path(&id).unwrap()).unwrap()
            })
            .collect();
        shown.sort();
        shown
    }

    /// The names of the files on the photo that holds `photo`, the current one marked.
    fn files_of(&self, photo: &str) -> Vec<(String, bool)> {
        let files = self.ws.attached_files(&self.holding(photo)).into_iter();
        files
            .map(|file| (file.name.unwrap(), file.current))
            .collect()
    }
}

fn import(ws: &mut Workspace, src: &Path) -> ImportExecutionSummary {
    import_with(ws, src, &ImportConfig::default())
}

fn import_with(ws: &mut Workspace, src: &Path, config: &ImportConfig) -> ImportExecutionSummary {
    let sources = [src.to_path_buf()];
    let (found, _) = scan_with_records(&sources, &Exclusions::new::<&str>(&[]).unwrap()).unwrap();
    let planned = plan(&found, ws.db(), config).unwrap();
    let summary = execute(&planned, ws, config, |_| {}, &CancellationToken::new()).unwrap();
    let failed = |outcome: &ImportOutcome| matches!(outcome, ImportOutcome::CorruptUnreadable(_));
    assert!(
        !summary.outcomes.iter().any(|(_, outcome)| failed(outcome)),
        "{summary:?}"
    );
    summary
}

fn current(names: &[&str]) -> Vec<(String, bool)> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), true))
        .collect()
}

/// Issue #1904: a file of any type in either form of the name is kept with its bytes and its name,
/// on the photo it is named after, and is in no view of its own.
#[test]
fn a_file_is_attached_to_the_photo_it_is_named_after_and_not_shown() {
    let mut lib = Fixture::with(&[
        "a.jpg",
        "a.arw",
        "a.jpg.dop",
        "a.arw.dop",
        "a.dop",
        "b.jpg",
        "b.xmp",
        "alone.dop",
    ]);
    assert_eq!(lib.shown(), ["a.jpg", "alone.dop", "b.jpg"]);
    assert_eq!(lib.files_of("a.arw"), current(&["a.arw.dop", "a.dop"]));
    assert_eq!(lib.files_of("a.jpg"), current(&["a.jpg.dop"]));
    assert_eq!(lib.files_of("b.jpg"), current(&["b.xmp"]));

    let file = lib.holding("a.dop");
    let state = lib.ws.asset(&file).unwrap();
    assert_eq!(state.sidecar.original_filename.as_deref(), Some("a.dop"));
    assert!(state.sidecar.stack_membership.get().is_none(), "no stack");
    assert_eq!(lib.ws.verify(&file).unwrap(), VerifyOutcome::Accept);
    let kept = fs::read(lib.ws.original_path(&file).unwrap()).unwrap();
    assert_eq!(kept, b"a.dop");

    // Nor is it in the cull queue, an album, a search, or the recency of its album.
    let neutral = lib.ws.assets_by_cull(CullFlag::Neutral);
    assert!(!neutral.contains(&file) && neutral.contains(&lib.holding("alone.dop")));
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let album = lib.ws.default_album_id();
    for selection in [
        CullSelection::Albums(vec![album]),
        CullSelection::Dates(None, None),
        CullSelection::Imported(lib.ws.asset_ids()),
    ] {
        let (ids, _) = lib.ws.select_to_cull(&selection, places).unwrap();
        assert_eq!(ids.len(), 4, "{selection:?}");
    }
    let found = lib.ws.search("", SearchScope::Library, places).unwrap();
    assert!(found.hits.iter().all(|hit| hit.id != file));
    let in_album = lib.ws.db().query_album_assets(&album.to_string(), 0, 10);
    assert_eq!(in_album.unwrap().len(), 3);

    // A run over the same folder finds everything held.
    let again = lib.import();
    assert_eq!((again.imported_count(), again.duplicate_count()), (0, 8));
}

/// A sidecar that was written after the photo was imported is attached to the photo the library has,
/// and one that came before its photo is attached when that comes.
#[test]
fn a_file_that_comes_in_another_run_than_its_photo_is_attached() {
    let mut lib = Fixture::with(&["a.arw"]);
    lib.write("a.arw.dop", "later");
    lib.import();
    assert_eq!(lib.files_of("a.arw"), current(&["a.arw.dop"]));

    let mut lib = Fixture::with(&["a.dop"]);
    assert_eq!(lib.shown(), ["a.dop"], "with no photo it stands for itself");
    let file = lib.holding("a.dop");
    lib.write("a.arw", "a.arw");
    let summary = lib.import();
    assert_eq!(summary.imported_count(), 1);
    assert_eq!(lib.shown(), ["a.arw"]);
    assert_eq!(lib.ws.photo_of(&file), Some(lib.holding("a.arw")));
    assert_eq!(lib.ws.verify(&file).unwrap(), VerifyOutcome::Accept);
}

/// The finding of #1927: editors write equal files for many photos. Each photo keeps its own,
/// whichever run brings it, and none is moved from one photo to another.
#[test]
fn photos_with_equal_files_keep_their_own_across_runs() {
    let mut lib = Fixture::new();
    for name in ["p", "q", "r"] {
        lib.write(&format!("{name}/{name}.arw"), name);
        lib.write(&format!("{name}/{name}.xmp"), "<preset/>");
        lib.import();
    }
    lib.import();
    assert_eq!(lib.shown(), ["p", "q", "r"]);
    assert_eq!(lib.all_holding("<preset/>").len(), 3);
    for name in ["p", "q", "r"] {
        assert_eq!(lib.files_of(name), current(&[&format!("{name}.xmp")]));
    }
    // They are no duplicates of each other, and no copies of one photo.
    assert_eq!(lib.ws.duplicates(), []);
    let one = lib.all_holding("<preset/>")[0];
    assert_eq!(lib.ws.photo_entries(&one).len(), 1);
}

/// One file that came before its photos goes to one of them, and the others get their own.
#[test]
fn a_file_that_was_alone_goes_to_one_photo_only() {
    let mut lib = Fixture::new();
    lib.write("a.xmp", "<preset/>");
    lib.import();
    for name in ["a", "b"] {
        lib.write(&format!("{name}.arw"), name);
        lib.write(&format!("{name}.xmp"), "<preset/>");
    }
    lib.import();
    assert_eq!(lib.files_of("a"), current(&["a.xmp"]));
    assert_eq!(lib.files_of("b").len(), 1);
    assert_eq!(lib.all_holding("<preset/>").len(), 2);
}

/// An edit writes the file again. The new one is current and the old one is kept.
#[test]
fn a_newer_version_is_current_and_the_older_is_kept() {
    let mut lib = Fixture::with(&["a.arw", "a.arw.dop"]);
    lib.write("a.arw.dop", "edited");
    lib.import();
    let names = vec![
        ("a.arw.dop".to_owned(), true),
        ("a.arw.dop".to_owned(), false),
    ];
    assert_eq!(lib.files_of("a.arw"), names);
    let files = lib.ws.attached_files(&lib.holding("a.arw"));
    assert_eq!(files[0].asset_id, lib.holding("edited"));
    assert_eq!(files[1].asset_id, lib.holding("a.arw.dop"));
    assert_eq!(lib.shown(), ["a.arw"]);
}

/// The files go to the trash with their photo and come back with it, whichever way it goes. One the
/// user deleted before stays there.
#[test]
fn files_follow_their_photo_to_the_trash_and_back() {
    let mut lib = Fixture::with(&["a.arw", "a.dop", "a.xmp", "b.arw", "b.dop"]);
    let (photo, dop, xmp) = (
        lib.holding("a.arw"),
        lib.holding("a.dop"),
        lib.holding("a.xmp"),
    );
    lib.ws.soft_delete(&xmp, 30).unwrap();
    lib.ws.soft_delete(&photo, 30).unwrap();
    assert!(lib.ws.is_trashed(&photo) && lib.ws.is_trashed(&dop));
    let window = |id: &Uuid| lib.ws.trash_entry(id).unwrap().retention_until;
    assert_eq!(window(&photo), window(&dop));
    assert_eq!(lib.shown(), ["b.arw"]);
    assert_eq!(lib.ws.trash_listing().len(), 3, "the trash lists each file");

    lib.ws.restore(&photo).unwrap();
    assert!(!lib.ws.is_trashed(&dop) && lib.ws.is_trashed(&xmp));
    assert_eq!(lib.files_of("a.arw"), current(&["a.dop"]));
    assert_eq!(lib.ws.verify(&dop).unwrap(), VerifyOutcome::Accept);

    lib.ws
        .apply_bulk(&[photo], BulkVerb::Trash(None), true)
        .unwrap();
    assert!(lib.ws.is_trashed(&dop));
    lib.ws
        .apply_bulk(&[photo], BulkVerb::Restore, true)
        .unwrap();
    assert!(!lib.ws.is_trashed(&dop));
    lib.ws.set_cull(&photo, CullFlag::Reject).unwrap();
    assert_eq!(lib.ws.reject_sweep(30).unwrap(), [photo]);
    assert!(lib.ws.is_trashed(&dop));
    assert!(!lib.ws.is_trashed(&lib.holding("b.dop")));
}

/// The file `id`'s sealed metadata, taken away until it is put back.
struct Lost {
    path: std::path::PathBuf,
    bytes: Vec<u8>,
}

impl Lost {
    fn take(ws: &Workspace, id: &Uuid) -> Self {
        let path = ws.metadata_blob_path(ws.asset(id).unwrap());
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        Self { path, bytes }
    }

    fn put_back(self) {
        fs::write(self.path, self.bytes).unwrap();
    }
}

fn left(ws: &Workspace, photo: &Uuid) -> Vec<(Uuid, bool)> {
    let left = ws.left_behind(&[*photo]).into_iter();
    left.map(|file| (file.asset_id, file.in_trash)).collect()
}

/// A file that cannot come back with its photo is named for as long as it stays in the trash. Restoring
/// the photo again, whichever way, or any other write of the photo brings it back.
#[test]
fn a_file_left_in_the_trash_is_named_and_comes_back_later() {
    type Again = fn(&mut Workspace, &Uuid);
    let again: [(&str, Again); 4] = [
        ("a restore", |ws, photo| ws.restore(photo).unwrap()),
        ("a bulk restore", |ws, photo| {
            let changed = ws.apply_bulk(&[*photo], BulkVerb::Restore, true).unwrap();
            assert_eq!(changed, [], "the photo is back already");
        }),
        ("an edit", |ws, photo| {
            ws.set_caption(photo, "back").unwrap();
        }),
        ("a second trip", |ws, photo| {
            ws.soft_delete(photo, 30).unwrap();
            ws.restore(photo).unwrap();
        }),
    ];
    for (what, again) in again {
        let mut lib = Fixture::with(&["a.arw", "a.dop"]);
        let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
        lib.ws.soft_delete(&photo, 30).unwrap();
        assert_eq!(left(&lib.ws, &photo), [], "{what}");
        let lost = Lost::take(&lib.ws, &file);
        lib.ws.restore(&photo).unwrap();
        assert!(!lib.ws.is_trashed(&photo) && lib.ws.is_trashed(&file));
        let named = lib.ws.left_behind(&[photo]);
        assert_eq!(named.len(), 1, "{what}");
        assert_eq!((named[0].asset_id, named[0].photo), (file, photo));
        assert_eq!(named[0].name.as_deref(), Some("a.dop"));
        assert!(named[0].reason.contains("sealed metadata"), "{named:?}");
        // It cannot be brought back yet, and stays named.
        lib.ws.restore(&photo).unwrap();
        assert_eq!(left(&lib.ws, &photo), [(file, true)], "{what}");

        lost.put_back();
        again(&mut lib.ws, &photo);
        assert!(!lib.ws.is_trashed(&file), "{what}");
        assert_eq!(left(&lib.ws, &photo), [], "{what}");
        assert_eq!(lib.ws.verify(&file).unwrap(), VerifyOutcome::Accept);
        assert!(lib.ws.restore(&photo).is_err(), "{what}: nothing is left");
    }
}

/// A file that stays out of the trash its photo went to is named, and goes there when the photo is put
/// there again.
#[test]
fn a_file_left_out_of_the_trash_is_named_and_follows_later() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
    let lost = Lost::take(&lib.ws, &file);
    lib.ws.soft_delete(&photo, 30).unwrap();
    assert_eq!(left(&lib.ws, &photo), [(file, false)]);
    // What another device put in the trash is that device's to take the file along to.
    let asked_by = |device: &Uuid| {
        let turn = Turn::of(lib.ws.asset(&photo).unwrap(), false, device).unwrap();
        turn.wants(lib.ws.asset(&file).unwrap())
    };
    assert!(asked_by(&lib.ws.account.device.device_id));
    assert!(!asked_by(&Uuid::from_u128(1)));
    lost.put_back();
    let changed = lib.ws.apply_bulk(&[photo], BulkVerb::Trash(None), true);
    assert_eq!(changed.unwrap(), [], "the photo is there already");
    assert!(lib.ws.is_trashed(&file));
    let window = |id: &Uuid| lib.ws.trash_entry(id).unwrap().retention_until;
    assert_eq!(window(&photo), window(&file));
    lib.ws.restore(&photo).unwrap();
    assert!(!lib.ws.is_trashed(&file), "they come back together");
}

/// Only what was left behind follows later: not a file the user put in the trash, or took out of it,
/// alone.
#[test]
fn a_write_of_a_photo_moves_no_file_the_user_moved() {
    let mut lib = Fixture::with(&["a.arw", "a.dop", "a.xmp"]);
    let (photo, dop, xmp) = (
        lib.holding("a.arw"),
        lib.holding("a.dop"),
        lib.holding("a.xmp"),
    );
    lib.ws.soft_delete(&xmp, 30).unwrap();
    lib.ws.soft_delete(&photo, 30).unwrap();
    lib.ws.restore(&photo).unwrap();
    lib.ws.soft_delete(&dop, 30).unwrap();
    assert_eq!(left(&lib.ws, &photo), []);
    lib.ws.set_caption(&photo, "an edit").unwrap();
    assert!(lib.ws.is_trashed(&dop) && lib.ws.is_trashed(&xmp));

    lib.ws.restore(&dop).unwrap();
    lib.ws.soft_delete(&photo, 30).unwrap();
    lib.ws.restore(&dop).unwrap();
    assert_eq!(left(&lib.ws, &photo), []);
    lib.ws.set_caption(&photo, "in the trash").unwrap();
    assert!(!lib.ws.is_trashed(&dop));
}

/// A file whose photo is gone for good is shown, so that nothing is out of reach.
#[test]
fn a_file_whose_photo_is_gone_is_shown() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
    lib.ws.soft_delete(&photo, 30).unwrap();
    lib.ws.restore(&file).unwrap();
    assert_eq!(lib.shown(), Vec::<String>::new(), "it waits for its photo");
    lib.ws.purge(&photo).unwrap();
    assert_eq!(lib.shown(), ["a.dop"]);
    assert_eq!(lib.ws.photo_of(&file), None);
}

/// The attachment is in the signed sidecar: a reopened library and a rebuilt index have it, and a
/// backup carries the file and restores it on its photo.
#[test]
fn a_backup_a_reopen_and_a_rebuild_keep_the_files() {
    let lib = Fixture::with(&["a.arw", "a.arw.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.arw.dop"));
    let archive = lib.src.path().join("backup.tar");
    lib.ws
        .export_backup_with_params(&archive, b"pw", FAST_PARAMS)
        .unwrap();

    let other = TempDir::new().unwrap();
    let mut b = Workspace::create_from_master(
        other.path(),
        b"device b",
        FAST_PARAMS,
        MasterKey::from_bytes(*lib.ws.account.master.as_bytes()),
        lib.ws.user_id(),
        &lib.ws.sealed_identity(),
    )
    .unwrap();
    b.extend_account_directory(&lib.ws.directory).unwrap();
    b.import_backup(&archive, b"pw").unwrap();
    drop(b);
    let b = Workspace::open(other.path(), b"device b", FAST_PARAMS).unwrap();
    assert_eq!(b.photo_of(&file), Some(photo));
    assert_eq!(b.attached_files(&photo).len(), 1);
    assert_eq!(
        fs::read(b.original_path(&file).unwrap()).unwrap(),
        b"a.arw.dop"
    );

    let row = |ws: &Workspace| ws.db().find_by_uuid(&file.to_string()).unwrap().unwrap();
    let before = row(&lib.ws);
    assert_eq!(before.attached_to, Some(photo.to_string()));
    crate::library::rebuild_index(&lib.ws.library).unwrap();
    assert_eq!(row(&lib.ws), before);
    assert_eq!(lib.shown(), ["a.arw"]);
}

/// The files leave with the original under names that an import attaches to it again, the current
/// version of each, and not with a photo in another format.
#[test]
fn an_export_writes_the_files_beside_their_photo_and_an_import_takes_them_back() {
    let mut lib = Fixture::with(&["a.jpg", "a.arw", "a.jpg.dop", "a.arw.dop", "a.xmp", "b.jpg"]);
    lib.write("a.arw.dop", "edited");
    lib.import();
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let out = TempDir::new().unwrap();
    let to = out.path().join("export");
    let options = ExportOptions {
        container: Container::Folder,
        ..ExportOptions::archive(Selection::Library)
    };
    let planned = lib.ws.plan_export(options, to.clone(), places).unwrap();
    assert_eq!(planned.renamed, [], "each has the name it came with");
    let written = lib.ws.export(&planned, &mut OriginalsHere, &mut |_| {
        std::ops::ControlFlow::Continue(())
    });
    written.unwrap();
    let with = |suffix: &str| {
        walkdir::WalkDir::new(&to)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .filter(|path| path.extension().is_some_and(|ext| ext == suffix))
            .map(|path| fs::read_to_string(path).unwrap())
            .collect::<BTreeSet<_>>()
    };
    let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(with("dop"), set(&["a.jpg.dop", "edited"]));
    assert!(with("xmp").contains("a.xmp"), "beside the exported XMP");

    let mut back = Fixture::new();
    import(&mut back.ws, &to);
    assert_eq!(back.files_of("a.jpg"), current(&["a.jpg.dop"]));
    assert_eq!(back.files_of("a.arw"), current(&["a.arw.dop", "a.xmp"]));
    assert_eq!(back.shown(), ["a.jpg", "b.jpg"]);

    // Named on its own, a file leaves on its own.
    let alone = ExportOptions::archive(Selection::Assets(vec![lib.holding("edited")]));
    let planned = lib.ws.plan_export(alone, to, places).unwrap();
    assert!(planned.entries().all(|e| e.asset == lib.holding("edited")));
}

/// A photo whose name is taken takes its files along to the name it gets. The user's own XMP goes
/// before the one Capsule writes, and a file whose name says no photo is named after its own.
#[test]
fn an_exported_file_is_named_after_its_photo() {
    use crate::export::RenameReason;

    let mut lib = Fixture::with(&["a.jpg", "a.jpg.dop", "a.xmp"]);
    lib.write("later/A.JPG", "another");
    lib.write("later/A.JPG.dop", "edited");
    lib.import();
    let options = ExportOptions::archive(Selection::Library);
    let planned = plan_of(&lib.ws, options, Path::new("/nowhere"));
    let of = |text: &str| {
        let id = lib.holding(text);
        let entry = planned
            .entries()
            .find(|entry| entry.asset == id && entry.role == crate::export::Role::Original);
        let path = &entry.unwrap().path;
        path.rsplit_once('/').unwrap().1.to_owned()
    };
    assert_eq!(of("a.jpg"), "a.jpg");
    assert_eq!(of("a.jpg.dop"), "a.jpg.dop");
    assert_eq!(of("a.xmp"), "a.xmp");
    assert_eq!(of("another"), "A (2).JPG");
    assert_eq!(of("edited"), "A (2).JPG.dop");
    let mut reasons: Vec<_> = planned.renamed.iter().map(|r| r.reason).collect();
    reasons.sort();
    assert_eq!(reasons, [RenameReason::Clash, RenameReason::FollowsPhoto]);
}

/// A photo that goes to another album takes its files along, and one put in a second album has them
/// in both.
#[test]
fn files_go_with_their_photo_to_another_album() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
    let trip = lib.ws.create_album("Trip").unwrap();
    let entry = lib.ws.add_to_album(&photo, trip).unwrap().asset_id;
    let there = lib.ws.attached_files(&entry);
    assert_eq!(there.len(), 1);
    let copy = there[0].asset_id;
    assert_eq!(lib.ws.asset(&copy).unwrap().album_id, trip);
    assert_eq!(lib.ws.verify(&copy).unwrap(), VerifyOutcome::Accept);
    assert_eq!(lib.ws.photo_entries(&file).len(), 2);
    lib.ws.add_to_album(&photo, trip).unwrap();
    assert_eq!(lib.ws.attached_files(&entry).len(), 1, "once");

    let best = lib.ws.create_album("Best").unwrap();
    let moved = lib.ws.move_to_album(&photo, best).unwrap().asset_id;
    let there = lib.ws.attached_files(&moved);
    assert_eq!(there.len(), 1);
    assert!(lib.ws.trash_entry(&file).unwrap().departed);
    // It went to the copy in Best and not to the older one in Trip, and so does a later edit.
    let gone = last_delete(lib.ws.asset(&file).unwrap()).unwrap();
    assert_eq!(gone.1, Some(link(&file, &there[0].asset_id)));
    lib.ws.set_caption(&file, "late").unwrap();
    let caption = |id: &Uuid| lib.ws.asset(id).unwrap().sidecar.caption.get().cloned();
    assert_eq!(caption(&there[0].asset_id), Some("late".to_owned()));
    assert_eq!(caption(&copy), None);
    assert_eq!(lib.ws.trash_listing(), []);
}

/// What the kept photo of two duplicates has not got, it is given.
#[test]
fn the_kept_duplicate_takes_the_files_of_the_other() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let keep = lib.holding("a.arw");
    let source = lib.src.path().join("a.arw");
    let album = lib.ws.default_album_id();
    let other = lib.ws.import_asset(album, &source).unwrap();
    let file = lib.src.path().join("other.dop");
    fs::write(&file, "of the other").unwrap();
    let options = crate::lifecycle::SignedImportOptions {
        attached_to: Some(other),
        ..Default::default()
    };
    let file = lib.ws.import_asset_with(album, &file, &options).unwrap();
    assert_eq!(lib.ws.duplicates().len(), 1);
    lib.ws.merge_duplicates(&keep, &[], None).unwrap();
    assert!(lib.ws.is_trashed(&other));
    assert_eq!(lib.ws.photo_of(&file.asset_id), Some(keep));
    assert_eq!(lib.ws.attached_files(&keep).len(), 2);
}

#[test]
fn a_file_is_attached_to_a_photo_of_its_album_only() {
    let mut lib = Fixture::with(&["a.arw", "a.dop", "b.arw", "c.dop"]);
    let id = |name: &str| lib.holding(name);
    let (a, a_dop, b, c) = (id("a.arw"), id("a.dop"), id("b.arw"), id("c.dop"));
    let trip = lib.ws.create_album("Trip").unwrap();
    let far = lib.ws.add_to_album(&b, trip).unwrap().asset_id;
    for (file, photo) in [(c, c), (c, far), (c, a_dop), (a, b)] {
        let refused = lib.ws.set_attachment(&file, Some(photo));
        assert!(matches!(refused, Err(LifecycleError::NotAttachable { .. })));
    }
    lib.ws.set_attachment(&c, Some(b)).unwrap();
    assert_eq!(lib.ws.photo_of(&c), Some(b));
    lib.ws.set_attachment(&c, None).unwrap();
    assert_eq!(lib.shown(), ["a.arw", "b.arw", "b.arw", "c.dop"]);
}

/// Another program can write a file under an asset's name. It is never taken for the original, not
/// even where that is not on this device, and an attached file still opens as itself.
#[test]
fn a_stray_file_is_never_opened_as_the_original() {
    let lib = Fixture::with(&["a.jpg", "a.xmp"]);
    let (photo, file) = (lib.holding("a.jpg"), lib.holding("a.xmp"));
    let original = lib.ws.original_path(&photo).unwrap();
    let name = photo.simple().to_string();
    for stray in ["xmp", "aaa", "jpg.dop"] {
        fs::write(original.with_file_name(format!("{name}.{stray}")), "stray").unwrap();
    }
    // Something may even claim the name of a picture.
    fs::write(original.with_file_name(format!("{name}.gif")), "stray").unwrap();
    let Fixture { ws, root, .. } = lib;
    drop(ws);
    let ws = Workspace::open(root.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.original_path(&photo).unwrap(), original);
    assert_eq!(ws.verify(&photo).unwrap(), VerifyOutcome::Accept);
    let kept = fs::read(ws.original_path(&file).unwrap()).unwrap();
    assert_eq!(kept, b"a.xmp");
    drop(ws);

    fs::remove_file(&original).unwrap();
    fs::remove_file(original.with_file_name(format!("{name}.gif"))).unwrap();
    let ws = Workspace::open(root.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.asset(&photo).unwrap().ext, "jpg");
    assert!(!ws.has_original(&photo));
}

/// The same where the stray is the only file there: its name must be the original's own, or its bytes.
#[test]
fn a_stray_file_alone_is_not_the_original() {
    let lib = Fixture::with(&["a.jpg", "a.dop", "b.jpg"]);
    let (photo, file, other) = (
        lib.holding("a.jpg"),
        lib.holding("a.dop"),
        lib.holding("b.jpg"),
    );
    let beside = |id: &Uuid, ext: &str| {
        let original = lib.ws.original_path(id).unwrap();
        original.with_file_name(format!("{}.{ext}", id.simple()))
    };
    for (id, stray) in [(&photo, "gif"), (&file, "xmp")] {
        fs::write(beside(id, stray), "stray").unwrap();
        fs::remove_file(lib.ws.original_path(id).unwrap()).unwrap();
    }
    // The signed bytes are the original under any name.
    let renamed = beside(&other, "gif");
    fs::rename(lib.ws.original_path(&other).unwrap(), &renamed).unwrap();
    let Fixture { ws, root, .. } = lib;
    drop(ws);
    let ws = Workspace::open(root.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(!ws.has_original(&photo) && !ws.has_original(&file));
    assert_eq!(ws.original_path(&other).unwrap(), renamed);
}

/// The window a file has in the trash is the photo's, so the two expire at once.
#[test]
fn a_file_is_restorable_for_as_long_as_its_photo() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
    lib.ws.soft_delete(&photo, 3).unwrap();
    let entry = lib.ws.trash_entry(&file).unwrap();
    let until = entry.retention_until.unwrap();
    assert!(!entry.is_restorable_at(until));
    assert!(entry.is_restorable_at(until - SignedDuration::from_secs(1)));
}

/// A file held on its own is a photo's only when its name says so too. Otherwise the photo would
/// have the bytes under the wrong name, and an edit would not be a version of them.
#[test]
fn a_file_of_another_name_is_not_taken_for_a_photos_own() {
    for rebuilt in [false, true] {
        let mut lib = Fixture::new();
        lib.write("z/z.xmp", "<preset/>");
        lib.write("a/b.xmp", "<other/>");
        lib.import();
        if rebuilt {
            crate::library::rebuild_index(&lib.ws.library).unwrap();
        }
        lib.write("a/a.arw", "raw");
        lib.write("a/a.xmp", "<preset/>");
        lib.write("a/b.arw", "raw b");
        lib.import();
        assert_eq!(lib.files_of("raw"), current(&["a.xmp"]));
        assert_eq!(lib.files_of("raw b"), current(&["b.xmp"]));
        assert_eq!(
            lib.all_holding("<other/>").len(),
            1,
            "that one had the name"
        );
        lib.write("a/a.xmp", "<edited/>");
        lib.import();
        let versions = [("a.xmp".to_owned(), true), ("a.xmp".to_owned(), false)];
        assert_eq!(lib.files_of("raw"), versions);
    }
}

/// Equal files of the two photos of a pair are two files, in the run that brings them and later.
#[test]
fn both_photos_of_a_pair_have_their_own_of_two_equal_files() {
    let mut lib = Fixture::new();
    for (name, bytes) in [("a.arw", "raw"), ("a.jpg", "jpeg")] {
        lib.write(name, bytes);
        lib.write(&format!("{name}.dop"), "<same/>");
    }
    for _ in 0..2 {
        lib.import();
        assert_eq!(lib.files_of("raw"), current(&["a.arw.dop"]));
        assert_eq!(lib.files_of("jpeg"), current(&["a.jpg.dop"]));
        assert_eq!(lib.all_holding("<same/>").len(), 2);
    }
}

/// An attached file put into an album by itself is there once, however often it is asked for.
#[test]
fn a_file_added_to_an_album_by_itself_is_added_once() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let file = lib.holding("a.dop");
    let trip = lib.ws.create_album("Trip").unwrap();
    let first = lib.ws.add_to_album(&file, trip).unwrap();
    let again = lib.ws.add_to_album(&file, trip).unwrap();
    assert!(first.created && !again.created);
    assert_eq!(first.asset_id, again.asset_id);
    assert_eq!(lib.ws.photo_of(&first.asset_id), None);
    // A move goes to that entry, and leaves nothing for the trash to show.
    let moved = lib.ws.move_to_album(&file, trip).unwrap();
    assert_eq!((moved.asset_id, moved.trashed), (first.asset_id, None));
    assert_eq!(lib.ws.trash_listing(), []);
}

/// A flag for the whole run is for the photos. The file beside one has none.
#[test]
fn a_flag_for_the_run_is_not_given_to_an_attached_file() {
    let mut lib = Fixture::new();
    for name in ["a.arw", "a.dop", "alone.dop"] {
        lib.write(name, name);
    }
    let config = ImportConfig {
        cull: CullFlag::Reject,
        ..ImportConfig::default()
    };
    import_with(&mut lib.ws, lib.src.path(), &config);
    let flag = |name: &str| lib.ws.cull_flag(&lib.holding(name));
    assert_eq!(flag("a.arw"), CullFlag::Reject);
    assert_eq!(flag("a.dop"), CullFlag::Neutral);
    assert_eq!(flag("alone.dop"), CullFlag::Reject);
}

/// An archive of `lib` in a plain folder, with the sidecars Capsule writes.
fn archive(lib: &Fixture, out: &TempDir) -> std::path::PathBuf {
    let to = out.path().join("export");
    let options = ExportOptions {
        container: Container::Folder,
        ..ExportOptions::archive(Selection::Library)
    };
    assert!(options.sidecars.xmp && options.sidecars.json);
    let planned = plan_of(&lib.ws, options, &to);
    let go_on = &mut |_: crate::export::Event<'_>| std::ops::ControlFlow::Continue(());
    let report = lib.ws.export(&planned, &mut OriginalsHere, go_on).unwrap();
    assert!(report.is_complete());
    to
}

fn plan_of(ws: &Workspace, options: ExportOptions, to: &Path) -> crate::export::Plan {
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    ws.plan_export(options, to.to_path_buf(), places).unwrap()
}

/// Capsule's own XMP may have both names an attached `.xmp` could have. The number it then gets
/// still says which photo it is of.
#[test]
fn an_exported_xmp_is_attached_again_beside_capsules_own() {
    for names in [
        &["a.jpg", "a.arw", "a.jpg.xmp", "a.arw.xmp"][..],
        &["a.arw", "a.arw.xmp", "a.xmp"][..],
    ] {
        let lib = Fixture::with(names);
        let out = TempDir::new().unwrap();
        let to = archive(&lib, &out);
        let mut back = Fixture::new();
        import(&mut back.ws, &to);
        assert_eq!(back.shown(), lib.shown(), "{names:?}");
        for name in names.iter().filter(|name| name.ends_with("xmp")) {
            let photo = |lib: &Fixture| {
                let photo = lib.ws.photo_of(&lib.holding(name)).unwrap();
                lib.ws.asset(&photo).unwrap().sidecar.hash
            };
            assert_eq!(photo(&back), photo(&lib), "{name}");
        }
    }
}

/// Issue #1991: an attached `.xmp` that an export of Capsule once wrote is no twin of its photo,
/// whichever of the two names it gets and whether or not a twin is written.
#[test]
fn an_attached_xmp_that_capsule_once_wrote_comes_back() {
    let capsules = format!(
        "{}>\n  </rdf:Description>",
        crate::export::document::XMP_HEAD
    );
    for (photos, name, xmp) in [
        (&["a.jpg"][..], "a.xmp", true),
        (&["a.jpg", "a.arw"][..], "a.arw.xmp", true),
        (&["a.jpg"][..], "a.xmp", false),
    ] {
        let mut lib = Fixture::with(photos);
        lib.write(name, &capsules);
        lib.import();
        assert_eq!(lib.all_holding(&capsules).len(), 1);
        let out = TempDir::new().unwrap();
        let to = out.path().join("export");
        let mut options = ExportOptions {
            container: Container::Folder,
            ..ExportOptions::archive(Selection::Library)
        };
        options.sidecars.xmp = xmp;
        let planned = plan_of(&lib.ws, options, &to);
        let go_on = &mut |_: crate::export::Event<'_>| std::ops::ControlFlow::Continue(());
        lib.ws.export(&planned, &mut OriginalsHere, go_on).unwrap();

        let mut back = Fixture::new();
        import(&mut back.ws, &to);

        let names: Vec<_> = planned.entries().map(|entry| &entry.path).collect();
        let photo_of = |lib: &Fixture| {
            let photo = lib.ws.photo_of(&lib.holding(&capsules)).unwrap();
            lib.ws.asset(&photo).unwrap().sidecar.hash
        };
        assert_eq!(photo_of(&back), photo_of(&lib), "{names:?}");
        // The photos and the attached file, and no twin.
        assert_eq!(back.ws.asset_ids().len(), photos.len() + 1, "{names:?}");
    }
}

/// A hidden photo hides its files: one that is named alone is refused, and one that was planned
/// before the photo was hidden is not written.
#[test]
fn a_file_of_a_hidden_photo_does_not_leave() {
    let mut lib = Fixture::with(&["a.arw", "a.dop"]);
    let (photo, file) = (lib.holding("a.arw"), lib.holding("a.dop"));
    let out = TempDir::new().unwrap();
    let alone = |include_hidden| ExportOptions {
        container: Container::Folder,
        include_hidden,
        ..ExportOptions::archive(Selection::Assets(vec![file]))
    };
    let before = plan_of(&lib.ws, alone(false), &out.path().join("before"));
    assert!(before.entries().any(|entry| entry.asset == file));
    lib.ws.set_hidden(&photo, true).unwrap();

    let go_on = &mut |_: crate::export::Event<'_>| std::ops::ControlFlow::Continue(());
    let report = lib.ws.export(&before, &mut OriginalsHere, go_on).unwrap();
    assert!(!report.is_complete() && !report.failed.is_empty());

    let after = plan_of(&lib.ws, alone(false), &out.path().join("after"));
    assert_eq!(after.entries().count(), 0);
    let refused: Vec<_> = after.refused.iter().map(|r| (r.asset, r.reason)).collect();
    assert_eq!(refused, [(file, crate::export::RefusalReason::Hidden)]);
    let asked = plan_of(&lib.ws, alone(true), &out.path().join("asked"));
    assert!(asked.entries().any(|entry| entry.asset == file));
}

/// The device that trashes or restores a photo signs that for its files as well. Another device
/// takes those records and adds none of its own, in whichever order they come.
#[test]
fn a_device_that_hears_of_a_delete_signs_none_for_the_files() {
    use crate::lifecycle::sync_apply::tests::{
        Pair, adopted_pair, entry as sent, history_of, live_wire,
    };

    fn pull(pair: &mut Pair, asset: Uuid) {
        let wire = live_wire(&pair.a, asset);
        let state = pair.a.asset(&asset).unwrap();
        let prior = state.chain.records().last().unwrap().prior_provenance_hash;
        let original = pair.a.original_path(&asset).unwrap();
        let feed = sent(state.album_id, &wire, prior);
        let history = history_of(&pair.a, asset);
        let done = pair
            .b
            .adopt_remote_history(feed.head(), &history, &original);
        assert!(done.unwrap().0.facts().is_some());
    }

    for photo_first in [true, false] {
        let (mut pair, _) = adopted_pair();
        let photo = pair.asset;
        let path = pair.staging.path().join("photo.jpg.dop");
        fs::write(&path, "settings").unwrap();
        let options = crate::lifecycle::SignedImportOptions {
            attached_to: Some(photo),
            ..Default::default()
        };
        let imported = pair.a.import_asset_with(pair.album, &path, &options);
        let file = imported.unwrap().asset_id;
        pull(&mut pair, file);
        assert_eq!(pair.b.photo_of(&file), Some(photo));

        let order = if photo_first {
            [photo, file]
        } else {
            [file, photo]
        };
        for trashed in [true, false] {
            if trashed {
                pair.a.soft_delete(&photo, 30).unwrap();
            } else {
                pair.a.restore(&photo).unwrap();
            }
            let head = |ws: &Workspace, id: &Uuid| ws.asset(id).unwrap().chain.head();
            let before = head(&pair.b, &order[1]);
            pull(&mut pair, order[0]);
            assert_eq!(head(&pair.b, &order[1]), before, "nothing is signed here");
            pull(&mut pair, order[1]);
            for asset in order {
                assert_eq!(pair.b.is_trashed(&asset), trashed, "{photo_first}");
                let heads = (head(&pair.b, &asset), head(&pair.a, &asset));
                assert_eq!(heads.0, heads.1, "{photo_first} {trashed}");
            }
        }
    }
}
