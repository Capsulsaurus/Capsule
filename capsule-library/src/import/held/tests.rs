use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::domain::ImportMode;
use tempfile::TempDir;
use uuid::Uuid;

use super::{HeldOriginal, LostMember};
use crate::import::executor::tests::signed_workspace;
use crate::import::scanner::scan;
use crate::import::{
    CancellationToken, FileForecast, ImportConfig, ImportExecutionSummary, ImportOutcome,
    SourceMetadataIndex, execute, foresee, plan, plan_by_reading,
};
use crate::lifecycle::Workspace;
use crate::progress::Progress;

const PASS: &[u8] = b"passphrase";

struct Fixture {
    source: TempDir,
    library: TempDir,
    asset: Uuid,
}

/// A library with one photo, and the source it was copied from.
fn fixture() -> Fixture {
    let source = TempDir::new().unwrap();
    let library = TempDir::new().unwrap();
    fs::write(source.path().join("a.jpg"), b"the bytes of a photo").unwrap();
    let mut ws = signed_workspace(library.path());
    let summary = import(&mut ws, source.path(), ImportMode::Copy);
    let [(_, ImportOutcome::Imported { asset_id, .. })] = &summary.outcomes[..] else {
        panic!("{:?}", summary.outcomes);
    };
    let asset = *asset_id;
    Fixture {
        source,
        library,
        asset,
    }
}

fn import(ws: &mut Workspace, source: &Path, import_mode: ImportMode) -> ImportExecutionSummary {
    let config = ImportConfig {
        import_mode,
        ..ImportConfig::default()
    };
    let scanned = scan(&[source.to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    execute(&planned, ws, &config, |_| {}, &CancellationToken::new()).unwrap()
}

impl Fixture {
    fn open(&self) -> Workspace {
        let kdf = capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        };
        Workspace::open(self.library.path(), PASS, kdf).unwrap()
    }

    fn photo(&self) -> PathBuf {
        self.source.path().join("a.jpg")
    }

    /// The files of the photo under `media/`.
    fn files(&self) -> Vec<PathBuf> {
        let name = self.asset.simple().to_string();
        let media = walkdir::WalkDir::new(self.library.path().join("media"));
        let files = media.into_iter().map(|entry| entry.unwrap().into_path());
        files
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&name)
            })
            .collect()
    }

    fn file(&self, ending: &str) -> PathBuf {
        let named = |path: &PathBuf| path.to_string_lossy().ends_with(ending);
        self.files().into_iter().find(named).expect(ending)
    }

    /// What a dry run says of each file.
    fn foretold(&self, ws: &Workspace) -> Vec<FileForecast> {
        let config = ImportConfig::default();
        let scanned = scan(&[self.source.path().to_path_buf()]).unwrap();
        let no_records = SourceMetadataIndex::empty();
        let mut planned = plan_by_reading(&scanned, ws.db(), &config, &no_records).unwrap();
        planned.look_at_held(ws).unwrap();
        let files = foresee(&planned, &no_records, &Progress::default())
            .unwrap()
            .into_iter();
        files.map(|(_, file)| file).collect()
    }
}

/// Have the index give `first`, and not one of `others`, for the bytes they share. It gives the row that
/// was written first, and each write of a row makes it the last.
fn found_first(ws: &Workspace, first: &Uuid, others: &[Uuid]) {
    let row = |id: &Uuid| ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
    for other in others {
        ws.db().upsert_asset(&row(other)).unwrap();
    }
    let hash = row(first).hash_sha256;
    let found = ws.db().find_by_hash(&hash).unwrap().unwrap();
    assert_eq!(found.uuid, first.to_string());
}

/// Nothing is wrong with the library, and it has `photos`.
fn assert_sound(ws: &Workspace, photos: usize) {
    let report = ws.check(true);
    assert_eq!(report.findings, []);
    assert_eq!((report.assets, report.strays.len()), (photos, 0));
}

/// Issue #2109: the source of a lost original was called a duplicate, and may be the last copy.
#[test]
fn a_lost_original_is_put_back_from_its_source() {
    for mode in [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate] {
        if mode == ImportMode::Relocate && cfg!(not(unix)) {
            continue;
        }
        for is_cut in [false, true] {
            let fx = fixture();
            let original = fx.file(".jpg");
            if is_cut {
                fs::write(&original, b"the bytes").unwrap();
            } else {
                fs::remove_file(&original).unwrap();
            }
            let mut ws = fx.open();
            let foretold = fx.foretold(&ws);
            assert!(
                matches!(
                    &foretold[..],
                    [FileForecast::Skip(ImportOutcome::OriginalPutBack { asset_id })]
                        if *asset_id == fx.asset
                ),
                "{foretold:?}"
            );
            assert_ne!(
                fs::read(&original).unwrap_or_default(),
                fs::read(fx.photo()).unwrap(),
                "a dry run puts nothing back"
            );

            let summary = import(&mut ws, fx.source.path(), mode);
            assert_eq!(
                (
                    summary.put_back_count(),
                    summary.duplicate_count(),
                    summary.imported_count(),
                    summary.error_count()
                ),
                (1, 0, 0, 0),
                "{mode:?}: {:?}",
                summary.outcomes
            );
            assert_eq!(
                summary.held_sources(),
                [],
                "nothing may take the source away"
            );
            assert_eq!(fs::read(&original).unwrap(), fs::read(fx.photo()).unwrap());
            assert_sound(&ws, 1);

            let summary = import(&mut ws, fx.source.path(), mode);
            assert_eq!(summary.duplicate_count(), 1, "it is a copy again");
        }
    }
}

/// A file in an archive has no path that the file system knows.
#[test]
fn a_lost_original_is_put_back_from_an_archive() {
    use std::io::Write as _;
    let fx = fixture();
    let original = fx.file(".jpg");
    fs::remove_file(&original).unwrap();
    let archive = fx.source.path().join("export.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("a.jpg", options).unwrap();
    zip.write_all(b"the bytes of a photo").unwrap();
    zip.finish().unwrap();
    let ws = fx.open();
    let member = LostMember {
        path: archive.join("a.jpg"),
        asset: fx.asset,
        state: HeldOriginal::Lost,
        in_trash: false,
    };
    let outcome = member.put_back(&ws);
    assert!(
        matches!(outcome, ImportOutcome::OriginalPutBack { .. }),
        "{outcome:?}"
    );
    assert_sound(&ws, 1);
}

/// What is in the trash stays there, and has its original again if someone takes it out.
#[test]
fn a_lost_original_in_the_trash_is_put_back_and_stays_in_the_trash() {
    let fx = fixture();
    let mut ws = fx.open();
    ws.soft_delete(&fx.asset, 30).unwrap();
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.in_trash_count(), 1, "its original is there");
    fs::remove_file(fx.file(".jpg")).unwrap();
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.in_trash_count(), 1, "{:?}", summary.outcomes);
    assert_eq!(fs::read(fx.file(".jpg")).unwrap(), b"the bytes of a photo");
    assert_eq!(
        ws.db()
            .find_by_uuid(&fx.asset.to_string())
            .unwrap()
            .map(|row| row.is_deleted),
        Some(true)
    );
}

/// Issue #2145: such a file was called a duplicate, and whoever clears the source for that and empties
/// the trash deletes the last copy.
#[test]
fn a_file_whose_copy_is_in_the_trash_is_told_apart_and_no_mode_takes_it() {
    let fx = fixture();
    let mut ws = fx.open();
    ws.soft_delete(&fx.asset, 30).unwrap();
    let foretold = fx.foretold(&ws);
    assert!(
        matches!(foretold[..], [FileForecast::Skip(ImportOutcome::DuplicateInTrash { asset_id })]
            if asset_id == fx.asset),
        "{foretold:?}"
    );
    for mode in [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate] {
        let summary = import(&mut ws, fx.source.path(), mode);
        let [(path, ImportOutcome::DuplicateInTrash { asset_id })] = &summary.outcomes[..] else {
            panic!("{:?}", summary.outcomes);
        };
        assert_eq!((path, *asset_id), (&fx.photo(), fx.asset));
        assert_eq!(
            (summary.in_trash_count(), summary.duplicate_count()),
            (1, 0)
        );
        assert_eq!(summary.held_sources(), [], "nothing for a Move to release");
        assert_eq!(fs::read(fx.photo()).unwrap(), b"the bytes of a photo");
        assert!(ws.is_trashed(&fx.asset), "nothing takes it out");
        assert_eq!(ws.asset_ids().len(), 1, "and it is not imported again");
    }
    ws.restore(&fx.asset).unwrap();
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(
        (summary.in_trash_count(), summary.duplicate_count()),
        (0, 1)
    );
}

/// A photo that was moved to another album leaves an entry in the trash. The library has the photo all
/// the same, whichever of the two the index gives first.
#[test]
fn a_file_with_a_copy_outside_the_trash_too_is_an_ordinary_duplicate() {
    let fx = fixture();
    let mut ws = fx.open();
    let album = ws.create_album("Trip").unwrap();
    let moved = ws.move_to_album(&fx.asset, album).unwrap().asset_id;
    for (first, other) in [(fx.asset, moved), (moved, fx.asset)] {
        found_first(&ws, &first, &[other]);
        let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
        let [(_, ImportOutcome::DuplicateSkipped { existing_uuid })] = &summary.outcomes[..] else {
            panic!("{:?}", summary.outcomes);
        };
        assert_eq!(*existing_uuid, moved.to_string());
    }
}

/// The move to another album takes the sidecar along as it takes the photo, and leaves both in the trash.
/// In the trash with their photo, both are told apart.
#[test]
fn a_sidecar_is_in_the_trash_only_if_its_photo_is() {
    let fx = fixture();
    fs::write(fx.source.path().join("a.jpg.xmp"), b"<x:xmpmeta/>").unwrap();
    let mut ws = fx.open();
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.imported_count(), 1, "{:?}", summary.outcomes);
    let album = ws.create_album("Trip").unwrap();
    let moved = ws.move_to_album(&fx.asset, album).unwrap().asset_id;
    for (duplicates, in_trash) in [(2, 0), (0, 2)] {
        if in_trash > 0 {
            ws.soft_delete(&moved, 30).unwrap();
        }
        let foretold = fx.foretold(&ws);
        let told = |file: &&FileForecast| {
            matches!(
                file,
                FileForecast::Skip(ImportOutcome::DuplicateInTrash { .. })
            )
        };
        assert_eq!(
            foretold.iter().filter(told).count(),
            in_trash,
            "{foretold:?}"
        );
        let summary = import(&mut ws, fx.source.path(), ImportMode::Move);
        assert_eq!(
            (summary.duplicate_count(), summary.in_trash_count()),
            (duplicates, in_trash),
            "{:?}",
            summary.outcomes
        );
        assert_eq!(summary.held_sources().len(), duplicates);
    }
}

/// With three entries of one photo, the one that has its original stands for it, not one that lost it.
#[test]
fn an_entry_that_has_its_original_goes_before_one_that_lost_it() {
    let fx = fixture();
    let mut ws = fx.open();
    let entries = ["One", "Two"].map(|name| {
        let album = ws.create_album(name).unwrap();
        ws.add_to_album(&fx.asset, album).unwrap().asset_id
    });
    ws.soft_delete(&fx.asset, 30).unwrap();
    for lost in entries {
        found_first(&ws, &fx.asset, &entries);
        let original = ws.original_path(&lost).unwrap();
        let aside = original.with_extension("aside");
        fs::rename(&original, &aside).unwrap();
        let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
        assert_eq!(summary.duplicate_count(), 1, "{:?}", summary.outcomes);
        assert!(!original.exists(), "nothing had to be put back");
        fs::rename(&aside, &original).unwrap();
    }
}

/// Its records can say what the original was, once they are repaired. Until then nothing is taken for
/// it, and nothing is said to be a copy.
#[test]
fn a_file_is_no_copy_of_a_photo_that_does_not_open_and_has_lost_its_original() {
    let fx = fixture();
    fs::remove_file(fx.file(".jpg")).unwrap();
    fs::write(fx.file("sidecar.cbor"), b"rot").unwrap();
    fs::write(fx.file("metadata.bin"), b"rot").unwrap();
    let mut ws = fx.open();
    assert!(ws.asset(&fx.asset).is_none(), "it does not open");
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    let [(_, outcome)] = &summary.outcomes[..] else {
        panic!("{:?}", summary.outcomes);
    };
    assert!(
        matches!(
            outcome,
            ImportOutcome::OriginalLost {
                needs_repair: true,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!((summary.error_count(), summary.duplicate_count()), (1, 0));
    assert!(fx.photo().exists());
}

/// With an original in its place it is a copy, as before, although the photo does not open.
#[test]
fn a_photo_that_does_not_open_and_has_its_original_is_still_held() {
    let fx = fixture();
    fs::write(fx.file("sidecar.cbor"), b"rot").unwrap();
    fs::write(fx.file("metadata.bin"), b"rot").unwrap();
    let mut ws = fx.open();
    assert!(ws.asset(&fx.asset).is_none(), "it does not open");
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.duplicate_count(), 1, "{:?}", summary.outcomes);
}

/// Nothing is left to compare the file with, so it comes in as a new photo, once. The check no longer
/// looks for the old one.
#[test]
fn a_photo_of_which_nothing_is_left_is_imported_again() {
    let fx = fixture();
    for file in fx.files() {
        fs::remove_file(file).unwrap();
    }
    fs::create_dir(fx.source.path().join("again")).unwrap();
    fs::copy(fx.photo(), fx.source.path().join("again/b.jpg")).unwrap();
    let mut ws = fx.open();
    assert_eq!(ws.check(false).findings.len(), 1, "the check misses it");
    let foretold = fx.foretold(&ws);
    let imports = foretold
        .iter()
        .filter(|file| matches!(file, FileForecast::Import { .. }));
    assert_eq!(imports.count(), 1, "{foretold:?}");

    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(
        (
            summary.imported_count(),
            summary.duplicate_count(),
            summary.error_count()
        ),
        (1, 1, 0),
        "{:?}",
        summary.outcomes
    );
    assert_sound(&ws, 1);
    drop(ws);
    let mut ws = fx.open();
    assert_sound(&ws, 1);
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.duplicate_count(), 2);
}

/// Its history says that it was in the trash, and no more than that is left. The check goes on naming
/// the old one while its days in the trash last, as nothing but its history can tell it from a purged
/// one.
#[test]
fn a_photo_of_which_only_its_history_in_the_trash_is_left_is_imported_again() {
    let fx = fixture();
    let mut ws = fx.open();
    ws.soft_delete(&fx.asset, 30).unwrap();
    drop(ws);
    for file in fx.files() {
        if !file.to_string_lossy().ends_with("provenance.cbor") {
            fs::remove_file(file).unwrap();
        }
    }
    assert_eq!(fx.files().len(), 1, "its history is left");
    let mut ws = fx.open();
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.imported_count(), 1, "{:?}", summary.outcomes);
    assert_eq!((summary.duplicate_count(), summary.error_count()), (0, 0));
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.duplicate_count(), 1, "{:?}", summary.outcomes);
    drop(ws);
    let ws = fx.open();
    let named = ws.check(true).findings;
    assert!(named.iter().all(|one| one.asset_id == fx.asset));
    let row = ws.db().find_by_uuid(&fx.asset.to_string()).unwrap();
    assert!(row.is_none(), "its row is gone, so that ends with its days");
}

/// An earlier version was told to import it with `--force`, and left the row of the lost one.
#[test]
fn the_row_of_a_lost_photo_goes_once_the_photo_is_there_under_another_id() {
    let fx = fixture();
    for file in fx.files() {
        fs::remove_file(file).unwrap();
    }
    let mut ws = fx.open();
    let config = ImportConfig {
        force_reimport_duplicates: true,
        ..ImportConfig::default()
    };
    let scanned = scan(&[fx.source.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    execute(
        &planned,
        &mut ws,
        &config,
        |_| {},
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(ws.check(false).findings.len(), 1, "the old row is left");
    let summary = import(&mut ws, fx.source.path(), ImportMode::Copy);
    assert_eq!(summary.duplicate_count(), 1, "{:?}", summary.outcomes);
    assert_sound(&ws, 1);
}
