use capsule_library::lifecycle::SignedImportOptions;

use super::*;
use crate::album;
use crate::failure::Failure;
use crate::output::{Report, outcome};

/// A library in its own directory, with a photo and a file attached to it that cannot be written:
/// a newer version wrote it.
pub(crate) struct Held {
    pub(crate) ws: Workspace,
    pub(crate) photo: Uuid,
    pub(crate) file: Uuid,
    pub(crate) scratch: tempfile::TempDir,
}

pub(crate) fn held() -> Held {
    let scratch = tempfile::tempdir().unwrap();
    let lib = scratch.path().join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let mut import = |name: &str, attached_to| {
        let source = scratch.path().join(name);
        std::fs::write(&source, name).unwrap();
        let options = SignedImportOptions {
            attached_to,
            ..Default::default()
        };
        let imported = ws.import_asset_with(album, &source, &options).unwrap();
        imported.asset_id
    };
    let photo = import("a.arw", None);
    let file = import("a.dop", Some(photo));
    ws.hold_newer(vec![file]);
    Held {
        ws,
        photo,
        file,
        scratch,
    }
}

/// The exit status of a run that ends with `report`.
pub(crate) fn status(report: &impl Report) -> u8 {
    let ended = outcome(report).err();
    ended.map_or(0, |error| Failure::of(&error).kind.exit_status())
}

#[test]
fn a_move_names_a_file_that_stays_and_is_partial() {
    let mut held = held();
    let best = held.ws.create_album("Best").unwrap();
    let report = album::relocate(&mut held.ws, best, &[held.photo]);
    assert_eq!(report.failed, 0);
    let left: Vec<Uuid> = report
        .left_behind
        .iter()
        .map(|left| left.asset_id)
        .collect();
    assert_eq!(left, [held.file]);
    assert_eq!(status(&report), 8);
}

/// A file that was left in the trash and cannot be copied either is named for the photo where the move
/// put it, and restoring the photo there brings it along.
#[test]
fn a_move_names_a_file_in_the_trash_for_the_photo_where_it_is_now() {
    let (mut held, entry, best) = moved_without_its_file();
    let again = album::add(&mut held.ws, best, &[entry]);
    assert_eq!(status(&again), 0, "{again:?}");
    assert_eq!(held.ws.attached_files(&entry).len(), 1);
}

/// A photo that was moved to another album while its file was in the trash and could not be copied, which
/// it can be now. Returns the entry and the album as well.
pub(crate) fn moved_without_its_file() -> (Held, Uuid, Uuid) {
    let mut held = held();
    let best = held.ws.create_album("Best").unwrap();
    held.ws.hold_newer(vec![]);
    held.ws.soft_delete(&held.photo, 30).unwrap();
    held.ws.hold_newer(vec![held.file]);
    held.ws.restore(&held.photo).unwrap();
    let original = held.ws.original_path(&held.file).unwrap();
    let away = held.scratch.path().join("away");
    std::fs::rename(&original, &away).unwrap();

    let report = album::relocate(&mut held.ws, best, &[held.photo]);
    let [placed] = &report.assets[..] else {
        panic!("{report:?}");
    };
    let album::Outcome::Added { entry } = placed.outcome else {
        panic!("{placed:?}");
    };
    let left: Vec<(Uuid, Uuid)> = report
        .left_behind
        .iter()
        .map(|left| (left.asset_id, left.photo))
        .collect();
    assert_eq!(left, [(held.file, entry)]);
    assert_eq!(status(&report), 8);

    std::fs::rename(&away, &original).unwrap();
    (held, entry, best)
}

/// The line names the file and the photo, says what happens to it, and what to run.
#[test]
fn a_line_says_which_file_and_what_to_do() {
    let mut held = held();
    held.ws.soft_delete(&held.photo, 30).unwrap();
    let mut left = of(&held.ws, &[held.photo]);
    let text = line(&left[0]);
    for part in [
        held.file.to_string(),
        "a.dop".to_owned(),
        format!("capsule trash delete --asset {}", held.photo),
    ] {
        assert!(text.contains(&part), "{text}");
    }
    left[0].in_trash = true;
    let text = line(&left[0]);
    assert!(text.contains("do not empty the trash"), "{text}");
    let command = format!("capsule trash restore --asset {}", held.photo);
    assert!(text.contains(&command), "{text}");
}
