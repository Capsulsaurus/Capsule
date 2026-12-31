use tempfile::TempDir;

use super::*;
use crate::db::rows::CachedRepresentationRow;
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

const ORIGINAL: &[u8] = b"\xFF\xD8\xFF the original";

fn library(lib: &TempDir) -> (Workspace, Uuid) {
    let src = TempDir::new().unwrap();
    let img = src.path().join("photo.jpg");
    fs::write(&img, ORIGINAL).unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let id = ws.import_asset(album, &img).unwrap();
    ws.tag_add(&id, "coast").unwrap();
    (ws, id)
}

fn reopen(lib: &TempDir) -> Workspace {
    Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap()
}

fn damage(report: &IntegrityReport) -> Vec<(Uuid, Damage)> {
    report
        .findings
        .iter()
        .map(|found| (found.asset_id, found.damage))
        .collect()
}

fn sidecar_file(ws: &Workspace, id: &Uuid) -> PathBuf {
    ws.sidecar_path(ws.asset(id).unwrap())
}

#[test]
fn a_sound_library_reports_nothing() {
    let lib = TempDir::new().unwrap();
    let (ws, _) = library(&lib);
    let report = ws.check(true);
    assert_eq!((report.assets, report.originals_hashed), (1, 1));
    assert_eq!(damage(&report), vec![]);
}

/// A photo in the trash can still be brought back, so what it lost is told like that of any other. One
/// that kept only its history, or its sealed metadata too, looks to an open like a purged one.
#[test]
fn what_a_photo_in_the_trash_lost_is_told() {
    use Damage::{MetadataLost, OriginalMissing, SidecarUnreadable};

    for (lost, expected) in [
        (&["jpg"][..], &[OriginalMissing][..]),
        (
            &["jpg", "sidecar.cbor"],
            &[SidecarUnreadable, OriginalMissing],
        ),
        (
            &["jpg", "sidecar.cbor", "metadata.bin"],
            &[SidecarUnreadable, MetadataLost, OriginalMissing],
        ),
    ] {
        for in_trash in [true, false] {
            let lib = TempDir::new().unwrap();
            let (mut ws, id) = library(&lib);
            if in_trash {
                ws.soft_delete(&id, 30).unwrap();
            }
            let original = ws.original_path(&id).unwrap();
            for ending in lost {
                let name = format!("{}.{ending}", id.simple());
                fs::remove_file(original.with_file_name(name)).unwrap();
            }
            drop(ws);
            let ws = reopen(&lib);
            let expected: Vec<_> = expected.iter().map(|damage| (id, *damage)).collect();
            assert_eq!(damage(&ws.check(true)), expected, "in trash: {in_trash}");
            // The server confirmed that it has the original, so its absence here is no damage.
            if lost.len() == 3 {
                let receipts = Record::Receipts.path_in(original.parent().unwrap(), &id);
                let other = TempDir::new().unwrap();
                let (confirmed, theirs) = library(&other);
                crate::lifecycle::reseal::tests::record_receipt(&confirmed, theirs);
                let kept = confirmed.original_path(&theirs).unwrap();
                let kept = Record::Receipts.path_in(kept.parent().unwrap(), &theirs);
                fs::copy(kept, receipts).unwrap();
                ws.db().remove_representations(&id.to_string()).unwrap();
                assert_eq!(damage(&ws.check(true)), expected[..2]);
            }
        }
    }
}

/// The sealed metadata brings such a photo back to the trash, with the time it had, and another copy
/// of the original makes it whole.
#[test]
fn a_photo_in_the_trash_that_lost_its_files_comes_back_whole() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = library(&lib);
    ws.soft_delete(&id, 30).unwrap();
    let until = ws.trash_entry(&id).unwrap().retention_until;
    fs::remove_file(ws.original_path(&id).unwrap()).unwrap();
    fs::remove_file(sidecar_file(&ws, &id)).unwrap();
    drop(ws);

    let mut ws = reopen(&lib);
    assert!(ws.trash_entry(&id).is_none());
    let mut report = ws.check(true);
    let sidecar = report.findings[0].clone();
    assert!(ws.repair(&sidecar).unwrap());
    assert_eq!(ws.trash_entry(&id).unwrap().retention_until, until);
    assert!(ws.tombstones().is_empty());
    ws.check_original(&id, true, &mut report);
    let missing = |found: &&Finding| found.damage == Damage::OriginalMissing;
    let missing: Vec<_> = report.findings.iter().filter(missing).collect();
    assert_eq!(missing.len(), 1, "told once");
    assert_eq!(missing[0].path, ws.media_path(ws.asset(&id).unwrap()));

    let copy = lib.path().join("copy");
    fs::write(&copy, ORIGINAL).unwrap();
    assert!(ws.put_back_original(&id, &copy).unwrap());
    assert_eq!(damage(&ws.check(true)), []);
    ws.restore(&id).unwrap();
}

/// What a file of lesser kind says is not that the photo is there: neither that of a live one nor that of
/// one in the trash. An original that is left by itself is there, and is told once.
#[test]
fn a_photo_of_which_only_a_lesser_file_is_left_is_lost() {
    for left in ["metadata.bin", "derivatives.cbor", "jpg.xmp", "jpg"] {
        for in_trash in [true, false] {
            let lib = TempDir::new().unwrap();
            let (mut ws, id) = library(&lib);
            if in_trash {
                ws.soft_delete(&id, 30).unwrap();
            }
            let original = ws.original_path(&id).unwrap();
            let file = |ending: &str| original.with_file_name(format!("{}.{ending}", id.simple()));
            fs::write(file(left), fs::read(file(left)).unwrap_or_default()).unwrap();
            for ending in ["jpg", "sidecar.cbor", "provenance.cbor", "metadata.bin"] {
                if ending != left {
                    fs::remove_file(file(ending)).unwrap();
                }
            }
            drop(ws);
            let report = reopen(&lib).check(true);
            let lost = match left {
                "jpg" => [(id, Damage::OriginalWithoutRecord)],
                _ => [(id, Damage::FilesMissing)],
            };
            assert_eq!(damage(&report), lost, "{left}, in trash: {in_trash}");
        }
    }
}

/// After the window of its delete, a photo in the trash that kept only its history is still told from a
/// purged one by its sealed metadata, or by its row in the index.
#[test]
fn a_photo_past_its_window_that_lost_its_files_is_told() {
    for (has_metadata, has_row) in [(true, false), (false, true), (false, false)] {
        let lib = TempDir::new().unwrap();
        let (mut ws, id) = library(&lib);
        ws.soft_delete(&id, 0).unwrap();
        let chain = ws.asset(&id).unwrap().chain.clone();
        let ended = ws.trash_entry(&id).unwrap().retention_until.unwrap();
        assert!(!was_never_purged(&chain, ended));
        let original = ws.original_path(&id).unwrap();
        fs::remove_file(sidecar_file(&ws, &id)).unwrap();
        fs::remove_file(&original).unwrap();
        if !has_metadata {
            let metadata = Record::SealedMetadata.path_in(original.parent().unwrap(), &id);
            fs::remove_file(metadata).unwrap();
        }
        drop(ws);
        let ws = reopen(&lib);
        let picture = ws.pictures_dir(original.parent().unwrap());
        let picture = picture.join(format!("{}.thumbnail.webp", id.simple()));
        fs::create_dir_all(picture.parent().unwrap()).unwrap();
        fs::write(&picture, "the last picture of it").unwrap();
        if !has_row {
            ws.db().purge_asset(&id.to_string()).unwrap();
        }
        let report = ws.check(true);
        let is_told = damage(&report).contains(&(id, Damage::OriginalMissing));
        assert_eq!(is_told, has_metadata || has_row, "{has_metadata} {has_row}");
        // No repair removes a picture of a photo that is reported as lost.
        assert_eq!(report.purged_pictures.is_empty(), is_told);
        if has_row {
            let named = IntegrityReport {
                purged_pictures: report.strays.clone(),
                ..IntegrityReport::default()
            };
            assert_eq!(ws.remove_purged_pictures(&named), Vec::<PathBuf>::new());
            // Nor where it cannot be told whether a purge was begun.
            let begun = lib.path().join(".library/purging");
            fs::write(&begun, "no folder").unwrap();
            assert_eq!(ws.remove_purged_pictures(&named), Vec::<PathBuf>::new());
            fs::remove_file(&begun).unwrap();
        }
        assert!(picture.exists());

        // A purge that was begun may have left the row.
        if has_row {
            let begun = lib.path().join(".library/purging");
            fs::create_dir_all(&begun).unwrap();
            fs::write(begun.join(id.simple().to_string()), "").unwrap();
            assert_eq!(damage(&ws.check(true)), []);
        }
    }
}

/// What a purge left is no damage, whether it was early or in time, and whatever the clock says.
#[test]
fn a_purged_photo_is_no_damage() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = library(&lib);
    let trashed = |ws: &Workspace| ws.asset(&id).unwrap().chain.clone();
    ws.soft_delete(&id, 30).unwrap();
    let in_trash = trashed(&ws);
    let until = ws.trash_entry(&id).unwrap().retention_until.unwrap();
    let now = until - jiff::SignedDuration::from_hours(24 * 30);
    let days = |days: i64| now + jiff::SignedDuration::from_hours(24 * days);
    assert!(was_never_purged(&in_trash, days(1)));
    assert!(
        !was_never_purged(&in_trash, days(31)),
        "it may be purged by then"
    );
    assert!(!was_never_purged(&in_trash, days(-1)), "the clock is wrong");

    ws.purge(&id).unwrap();
    drop(ws);
    let ws = reopen(&lib);
    assert_eq!(ws.tombstones().len(), 1);
    assert_eq!(damage(&ws.check(true)), []);
    let chain = &ws.purged[&id];
    for at in [-1, 0, 1, 31] {
        assert!(!was_never_purged(chain, days(at)), "{at}");
    }
}

/// A flipped byte in an original is found by hashing it and by nothing else. The damaged file is
/// kept, and only the signed original takes its place.
#[test]
fn a_rotten_original_is_quarantined_and_put_back() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    let path = ws.original_path(&id).unwrap();
    let rotten = b"\xFF\xD8\xFF the 0riginal";
    fs::write(&path, rotten).unwrap();
    assert_eq!(damage(&ws.check(false)), vec![]);
    let cut = ws.check_within(Some(1));
    assert!(cut.cut_short, "one byte is not enough to say it is sound");
    assert_eq!((damage(&cut), cut.originals_hashed), (vec![], 0));
    let report = ws.check(true);
    assert!(!report.cut_short);
    assert_eq!(damage(&report), vec![(id, Damage::OriginalCorrupt)]);
    assert!(!report.findings[0].server_copy, "no receipt: the only copy");

    let fetched = lib.path().join("fetched");
    fs::write(&fetched, b"something else").unwrap();
    assert!(matches!(
        ws.put_back_original(&id, &fetched),
        Err(LifecycleError::OriginalMismatch(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), rotten, "nothing moved");

    fs::write(&fetched, ORIGINAL).unwrap();
    assert!(ws.put_back_original(&id, &fetched).unwrap());
    assert_eq!(fs::read(&path).unwrap(), ORIGINAL);
    assert_eq!(damage(&ws.check(true)), vec![]);
    let held = ws.quarantined();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].damage, Damage::OriginalCorrupt);
    assert_eq!(fs::read(&held[0].file).unwrap(), rotten);
    assert_eq!(lib.path().join(&held[0].origin), path);

    // A sound original is never moved, whatever the caller believes.
    assert!(!ws.put_back_original(&id, &fetched).unwrap());
    assert_eq!(ws.quarantined().len(), 1);
    ws.discard_quarantined(&held[0].id).unwrap();
    assert!(ws.quarantined().is_empty());
}

/// An original this device imported stays its own through a repair, damaged or missing, with or
/// without its cache row, and whether or not the server gave a receipt for it, so the sweep still
/// may not take it. Absent with a receipt and no row is what a gated release leaves.
#[test]
fn a_repaired_import_is_never_the_sweeps_to_take() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    let path = ws.original_path(&id).unwrap();
    let fetched = lib.path().join("fetched");
    fs::write(&fetched, ORIGINAL).unwrap();
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    let cases =
        [false, true].map(|receipt| cases.map(|(missing, rowless)| (receipt, missing, rowless)));
    for (receipt, missing, rowless) in cases.into_iter().flatten() {
        if receipt {
            crate::lifecycle::reseal::tests::record_receipt(&ws, id);
        }
        fs::write(&path, b"rot").unwrap();
        if missing {
            fs::remove_file(&path).unwrap();
        }
        if rowless {
            ws.db().remove_representations(&id.to_string()).unwrap();
        }
        assert!(ws.put_back_original(&id, &fetched).unwrap());
        let swept = crate::library::cache_sweep(ws.db(), ws.root(), 0).unwrap();
        assert!(
            swept.evicted.is_empty(),
            "receipt {receipt}, missing {missing}, rowless {rowless}"
        );
        assert_eq!(fs::read(&path).unwrap(), ORIGINAL);
    }
}

/// Another device's original with no cache row is the server's once it is fetched back, whether a
/// damaged copy was here or none.
#[test]
fn another_devices_original_put_back_without_a_row_is_the_sweeps_to_take() {
    let (pair, _) = crate::lifecycle::sync_apply::tests::adopted_pair();
    let (ws, id) = (pair.b, pair.asset);
    let path = ws.original_path(&id).unwrap();
    let fetched = pair.staging.path().join("fetched");
    fs::write(&fetched, &pair.original).unwrap();
    for missing in [false, true] {
        fs::write(&path, b"rot").unwrap();
        if missing {
            fs::remove_file(&path).unwrap();
        }
        ws.db().remove_representations(&id.to_string()).unwrap();
        assert!(ws.put_back_original(&id, &fetched).unwrap());
        let swept = crate::library::cache_sweep(ws.db(), ws.root(), 0).unwrap();
        assert_eq!(swept.evicted.len(), 1, "missing {missing}");
    }
}

/// An original this device made and holds no receipt for is reported when it is gone. One the
/// server gave it may be absent.
#[test]
fn a_missing_original_is_damage_only_when_it_belongs_here() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    fs::remove_file(ws.original_path(&id).unwrap()).unwrap();
    drop(ws);
    let ws = reopen(&lib);
    assert_eq!(
        damage(&ws.check(false)),
        vec![(id, Damage::OriginalMissing)]
    );
}

/// A sidecar that does not decode hides the asset. The one its chain commits to is sealed beside
/// it, so the repair brings the asset and its edit back and keeps the damaged file.
#[test]
fn a_damaged_sidecar_is_rebuilt_from_the_sealed_metadata() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    let path = sidecar_file(&ws, &id);
    let sound = fs::read(&path).unwrap();
    drop(ws);
    fs::write(&path, b"torn").unwrap();

    let mut ws = reopen(&lib);
    assert!(ws.asset(&id).is_none());
    let report = ws.check(false);
    assert_eq!(damage(&report), vec![(id, Damage::SidecarUnreadable)]);
    assert!(ws.repair(&report.findings[0]).unwrap());
    assert_eq!(fs::read(&path).unwrap(), sound);
    let tags = &ws.asset(&id).unwrap().sidecar.tags_user;
    assert!(tags.value().contains("coast"));
    assert_eq!(fs::read(&ws.quarantined()[0].file).unwrap(), b"torn");
    assert_eq!(damage(&ws.check(true)), vec![]);

    // The report has aged: the sidecar is sound now and stays.
    assert!(!ws.repair(&report.findings[0]).unwrap());
    assert_eq!(ws.quarantined().len(), 1);
}

/// A sidecar edited behind the library's back still decodes, and its signature gives it away.
#[test]
fn a_forged_sidecar_is_refused_and_rebuilt() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = library(&lib);
    let path = sidecar_file(&ws, &id);
    let mut forged = ws.asset(&id).unwrap().sidecar.clone();
    forged.content_type = "image/png".into();
    fs::write(&path, forged.to_canonical_vec()).unwrap();
    let report = ws.check(false);
    assert_eq!(damage(&report), vec![(id, Damage::SidecarRefused)]);
    assert!(ws.repair(&report.findings[0]).unwrap());
    assert_eq!(damage(&ws.check(false)), vec![]);
}

/// An older version of the sidecar put back by a copy of the folder is signed and decodes, and only
/// the chain says it is not the one in effect. Editing it would lose the tag, so the library does not
/// open the asset on it, the index does not show it, and the repair brings the sealed one back.
#[test]
fn an_older_sidecar_put_back_is_refused_and_rebuilt() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = library(&lib);
    let path = sidecar_file(&ws, &id);
    let older = fs::read(&path).unwrap();
    ws.tag_add(&id, "dusk").unwrap();
    // A record that seals no metadata leaves the sidecar the one in effect.
    ws.soft_delete(&id, 30).unwrap();
    ws.restore(&id).unwrap();
    let sound = fs::read(&path).unwrap();
    assert_eq!(damage(&ws.check(false)), vec![]);

    fs::write(&path, &older).unwrap();
    assert_eq!(damage(&ws.check(false)), vec![(id, Damage::SidecarRefused)]);
    drop(ws);
    fs::remove_file(lib.path().join("index/library.sqlite")).unwrap();
    let library = crate::library::open_library(lib.path()).unwrap();
    crate::library::rebuild_index(&library).unwrap();
    assert_eq!(library.db.find_by_uuid(&id.to_string()).unwrap(), None);
    drop(library);

    let mut ws = reopen(&lib);
    assert!(ws.asset(&id).is_none());
    let report = ws.check(false);
    assert_eq!(damage(&report), vec![(id, Damage::SidecarRefused)]);
    assert!(ws.repair(&report.findings[0]).unwrap());
    assert_eq!(fs::read(&path).unwrap(), sound);
    let tags = ws.asset(&id).unwrap().sidecar.tags_user.value();
    assert!(tags.contains("dusk"));
}

/// A sidecar another device of the account signed is sound here, and one that is damaged is rebuilt
/// under that device's signature, not this one's.
#[test]
fn another_devices_sidecar_is_sound_and_rebuilt_as_it_signed_it() {
    let (pair, _) = crate::lifecycle::sync_apply::tests::adopted_pair();
    let (mut ws, id) = (pair.b, pair.asset);
    assert_eq!(damage(&ws.check(true)), vec![]);
    let author = ws.asset(&id).unwrap().sidecar.author();
    assert_ne!(author, Some(ws.author()));

    let path = sidecar_file(&ws, &id);
    let sound = fs::read(&path).unwrap();
    let mut forged = ws.asset(&id).unwrap().sidecar.clone();
    forged.content_type = "image/png".into();
    fs::write(&path, forged.to_canonical_vec()).unwrap();
    let report = ws.check(false);
    assert_eq!(damage(&report), vec![(id, Damage::SidecarRefused)]);
    assert!(ws.repair(&report.findings[0]).unwrap());
    assert_eq!(fs::read(&path).unwrap(), sound);
    assert_eq!(damage(&ws.check(false)), vec![]);
}

#[test]
fn an_original_without_a_record_is_set_aside_whole() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = library(&lib);
    let stray = Uuid::now_v7();
    let path = ws
        .original_path(&id)
        .unwrap()
        .with_file_name(format!("{}.jpg", stray.simple()));
    fs::write(&path, b"nobody's photo").unwrap();
    let report = ws.check(false);
    assert_eq!(
        damage(&report),
        vec![(stray, Damage::OriginalWithoutRecord)]
    );
    assert!(ws.repair(&report.findings[0]).unwrap());
    assert!(!path.exists());
    assert_eq!(
        fs::read(&ws.quarantined()[0].file).unwrap(),
        b"nobody's photo"
    );
    assert_eq!(damage(&ws.check(false)), vec![]);
}

/// Cache rows and files of an asset nobody knows go. Those of an asset that merely failed to
/// open stay, and nothing under `media/` is deleted whatever a row names.
#[test]
fn only_the_cache_of_an_unknown_asset_is_pruned() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    let original = ws.original_path(&id).unwrap();
    let relative = |path: &Path| {
        path.strip_prefix(lib.path())
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    let unknown = Uuid::now_v7();
    let cached = lib.path().join("index").join("stray.jxl");
    fs::write(&cached, b"thumbnail").unwrap();
    for (tier, path) in [
        ("thumbnail", relative(&cached)),
        ("original", relative(&original)),
    ] {
        ws.db()
            .upsert_representation(&CachedRepresentationRow {
                uuid: unknown.to_string(),
                tier: tier.into(),
                format: Some("jxl".into()),
                bytes: 9,
                path,
                last_accessed_at: 0,
                pinned: false,
                is_owned_original: false,
            })
            .unwrap();
    }
    fs::write(sidecar_file(&ws, &id), b"torn").unwrap();
    drop(ws);

    let ws = reopen(&lib);
    assert!(ws.asset(&id).is_none(), "damaged, but known");
    assert_eq!(ws.prune_cache_entries().unwrap(), 1);
    assert!(!cached.exists());
    assert!(original.exists());
    assert_eq!(
        ws.db().represented_assets().unwrap(),
        vec![id.to_string()],
        "the damaged asset keeps its rows"
    );
}

/// A sidecar that does not read may have carried this device's highest counter, so no counter it
/// could have carried is issued again.
#[test]
fn an_unread_sidecar_never_repeats_an_add_counter() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = library(&lib);
    let issued = ws.counter.peek();
    let path = sidecar_file(&ws, &id);
    drop(ws);
    fs::write(&path, b"torn").unwrap();
    assert!(reopen(&lib).counter.peek() > issued);
}
