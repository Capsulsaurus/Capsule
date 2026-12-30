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
    assert!(text.contains("deleted for good"), "{text}");
    let command = format!("capsule trash restore --asset {}", held.photo);
    assert!(text.contains(&command), "{text}");
}
