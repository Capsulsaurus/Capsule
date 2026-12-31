//! A HEIC that breaks the system's decoder costs its picture and no run
//! ([#2113](https://github.com/Capsulsaurus/Capsule/issues/2113)).
//!
//! The process that reads a HEIC is a shell script here. It is set for the whole test process, so
//! this file has one test. What the script does goes by the last word of the photo.
#![cfg(all(unix, feature = "media-heic-decode"))]

use std::fs;
use std::path::Path;
use std::time::Duration;

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::decoder::{Helper, heic_turned_away, start_with};
use capsule_library::import::{
    CancellationToken, ImportConfig, ImportExecutionSummary, ImportOutcome, execute, plan,
    scan_paths,
};
use capsule_library::lifecycle::{DerivativeStatus, Workspace};

const PHONE: &[u8] = include_bytes!("../../capsule-core/src/media/decode/heic/fixtures/phone.heic");

/// Answers with CBOR: what was found, and an 80 x 120 picture.
const SCRIPT: &str = r#"
if [ "$1" = look ]; then
    printf '\241eFound\244hhardware\364fffmpeg\241bOka9glibrary\366eunfit\366'
    exit
fi
photo=$(mktemp "$0/photo.XXXXXX"); cat > "$photo"
if [ -e "$0/crashes" ] && tail -c 5 "$photo" | grep -q crash; then kill -SEGV $$; fi
if [ -e "$0/crashes" ] && tail -c 5 "$photo" | grep -q sleep; then exec sleep 600; fi
printf '\241fPixels\242ewidth\030\120fheight\030\170'
head -c 38400 /dev/zero
"#;

fn import(ws: &mut Workspace, photos: &Path) -> ImportExecutionSummary {
    let config = ImportConfig::default();
    let scan = scan_paths(&[photos.to_path_buf()]).expect("the photos are listed");
    let plan = plan(&scan, ws.db(), &config).expect("the import is planned");
    execute(&plan, ws, &config, |_| (), &CancellationToken::new()).expect("the import runs")
}

fn status(summary: &ImportExecutionSummary, name: &str) -> DerivativeStatus {
    let mut outcomes = summary.outcomes.iter();
    let (_, outcome) = outcomes
        .find(|(path, _)| path.ends_with(name))
        .expect("it has an outcome");
    match outcome {
        ImportOutcome::Imported { derivatives, .. } => *derivatives,
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn a_photo_that_crashes_the_decoder_is_imported_and_stops_no_run() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    let photos = dir.path().join("photos");
    let library = dir.path().join("library");
    for folder in [&scratch, &photos, &library] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(scratch.join("crashes"), "").unwrap();
    for (name, last) in [
        ("a", "crash"),
        ("b", "fine."),
        ("c", "sleep"),
        ("d", "good."),
    ] {
        let photo = [PHONE, last.as_bytes()].concat();
        fs::write(photos.join(name).with_extension("heic"), photo).unwrap();
    }
    start_with(Helper::new(
        "/bin/sh".into(),
        vec!["-c".into(), SCRIPT.into(), scratch.clone().into()],
        Duration::from_secs(3),
    ));

    let fast = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(&library, b"passphrase", fast).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();

    let first = import(&mut ws, &photos);
    assert_eq!((first.imported_count(), first.error_count()), (4, 0));
    assert_eq!(first.stopped, None);
    for (name, expected) in [
        ("a.heic", DerivativeStatus::DecodeFailed),
        ("b.heic", DerivativeStatus::Decoded),
        ("c.heic", DerivativeStatus::DecodeFailed),
        ("d.heic", DerivativeStatus::Decoded),
    ] {
        assert_eq!(status(&first, name), expected, "{name}");
    }
    // The next run has nothing to do with either.
    let second = import(&mut ws, &photos);
    assert_eq!((second.imported_count(), second.duplicate_count()), (0, 4));

    // Nor does it stop the run that makes missing pictures, which names both.
    let cancel = CancellationToken::new();
    let still_broken = ws.make_missing_derivatives(&cancel, |_| ()).unwrap();
    assert_eq!((still_broken.complete, still_broken.failed.len()), (2, 2));
    assert_eq!((still_broken.made, still_broken.remaining), (0, 0));
    for (_, why) in &still_broken.failed {
        assert!(
            why.contains("does not say that the file is damaged"),
            "{why}"
        );
    }

    // With a decoder that reads them, the same command makes the pictures of these two alone.
    fs::remove_file(scratch.join("crashes")).unwrap();
    let mended = ws.make_missing_derivatives(&cancel, |_| ()).unwrap();
    assert_eq!((mended.complete, mended.made), (2, 2));
    assert_eq!((mended.thumbnails, mended.previews), (2, 2));
    assert_eq!(heic_turned_away(), None);
}
