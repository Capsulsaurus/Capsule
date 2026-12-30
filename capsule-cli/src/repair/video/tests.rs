use std::io::Cursor;

use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::drop::{DropAdopter, LinkCaps, UploadLinkIssuer, seal_drop};
use capsule_core::media::video::fixtures::mov;

use super::super::tests::{FAST_KDF, Scratch};
use super::*;

const APPLY: RepairRequest = RepairRequest {
    apply: true,
    limit: None,
};

/// A clip whose container says all three facts. `salt` keeps two of them apart.
fn clip(salt: u8) -> Vec<u8> {
    let mut clip = mov(*b"hvc1", 30_000, 1001, 3_004);
    clip.extend([0, 0, 0, 9, b'f', b'r', b'e', b'e', salt]);
    clip
}

fn facts() -> VideoInfo {
    VideoInfo::new(
        Some(b"hvc1"),
        Some([30_000, 1001]),
        Some(std::time::Duration::from_millis(3_004)),
    )
    .expect("facts")
}

/// `clip` with its index hidden, so that an import records no facts of it.
fn without_index(clip: &[u8]) -> Vec<u8> {
    let at = clip.windows(4).position(|name| name == b"moov");
    let at = at.expect("an index");
    [&clip[..at], b"free", &clip[at + 4..]].concat()
}

/// Import `clip` as a version that did not read containers did: held whole, with no facts recorded.
fn import_as_before(scratch: &Scratch, ws: &mut Workspace, name: &str, clip: &[u8]) -> Uuid {
    let id = import(scratch, ws, name, &without_index(clip));
    assert_eq!(video_of(ws, id), None);
    std::fs::write(ws.original_path(&id).expect("original"), clip).expect("write");
    id
}

fn import(scratch: &Scratch, ws: &mut Workspace, name: &str, bytes: &[u8]) -> Uuid {
    let album = ws.default_album_id();
    ws.import_asset(album, &scratch.file(name, bytes))
        .expect("import")
}

fn video_of(ws: &Workspace, id: Uuid) -> Option<VideoInfo> {
    ws.asset(&id).expect("asset").sidecar.video.clone()
}

fn records(ws: &Workspace, id: Uuid) -> usize {
    ws.asset(&id).expect("asset").chain.records().len()
}

#[test]
fn a_video_without_facts_gets_what_an_import_records_and_nothing_else_changes() {
    let scratch = Scratch::new();
    let mut ws = scratch.workspace();
    let old = import_as_before(&scratch, &mut ws, "old.mov", &clip(1));
    let new = import(&scratch, &mut ws, "new.mov", &clip(2));
    let silent = import(&scratch, &mut ws, "silent.mp4", b"no container at all");
    let photo = import(&scratch, &mut ws, "photo.jpg", b"\xFF\xD8\xFF a photo");
    assert_eq!(video_of(&ws, new), Some(facts()));

    let expected = Detection {
        scanned: 3,
        affected: vec![(old, facts())],
        recorded: 1,
        without_facts: 1,
        ..Default::default()
    };
    let dry = run(&mut ws, RepairRequest::default()).expect("dry run");
    assert_eq!(dry.detection, expected);
    assert!(!dry.applied && dry.corrected.is_empty());
    assert_eq!((video_of(&ws, old), records(&ws, old)), (None, 1));

    let before = ws.asset(&old).expect("asset").sidecar.clone();
    let applied = run(&mut ws, APPLY).expect("apply");
    assert_eq!(applied.detection, expected);
    assert_eq!(applied.corrected, [old]);
    assert!(!applied.limit_reached);

    let mut after = ws.asset(&old).expect("asset").sidecar.clone();
    assert_eq!(after.video.take(), Some(facts()));
    // Every new revision has these two of its own.
    after.provenance_chain_hash = before.provenance_chain_hash;
    after.signature = before.signature.clone();
    assert_eq!(after, before, "only `video` changed");
    // The bytes that were signed, which are not those the facts were read from.
    let original = ws.original_path(&old).expect("original");
    std::fs::write(original, without_index(&clip(1))).expect("write");
    for (id, count) in [(old, 2), (new, 1), (silent, 1), (photo, 1)] {
        assert_eq!(records(&ws, id), count);
        assert_eq!(ws.verify(&id).expect("verify"), VerifyOutcome::Accept);
    }
    assert!(run(&mut ws, APPLY).expect("again").corrected.is_empty());
}

/// Each of these is left as it is, and named apart from the others.
#[test]
fn a_video_that_cannot_or_must_not_be_read_is_left_alone() {
    let scratch = Scratch::new();
    let mut ws = scratch.workspace();
    let trashed = import_as_before(&scratch, &mut ws, "trashed.mov", &clip(1));
    ws.soft_delete(&trashed, 30).expect("trash");
    let elsewhere = import_as_before(&scratch, &mut ws, "elsewhere.mov", &clip(2));
    std::fs::remove_file(ws.original_path(&elsewhere).expect("original")).expect("evict");
    let short = import_as_before(&scratch, &mut ws, "short.mov", &clip(3));
    let cut = &clip(3)[..clip(3).len() - 9];
    std::fs::write(ws.original_path(&short).expect("original"), cut).expect("cut");
    assert!(read_facts(Cursor::new(cut.to_vec())).unwrap().is_some());

    let album = ws.default_album_id();
    let link = UploadLinkIssuer::create_link(&mut ws, LinkCaps::default(), None).expect("link");
    let sealed = seal_drop(
        &clip(4),
        &link.drop_pubkey,
        link.link_id,
        "video/quicktime",
        Some("guest.mov"),
    );
    let drop_id = ws.receive_drop(link.link_id, sealed.expect("seal"));
    let guests = DropAdopter::adopt(&mut ws, drop_id.expect("receive"), album).expect("adopt");
    let guests = guests.asset_id();

    let summary = run(&mut ws, APPLY).expect("apply");
    let found = &summary.detection;
    assert_eq!(found.scanned, 4);
    assert_eq!(found.trashed, [trashed]);
    assert_eq!(found.not_on_device, [elsewhere]);
    assert_eq!(found.from_guest, [guests]);
    assert_eq!(found.unreadable.len(), 1);
    assert_eq!(found.unreadable[0].0, short);
    assert!(summary.corrected.is_empty() && found.affected.is_empty());
    for id in [trashed, elsewhere, guests, short] {
        assert_eq!(video_of(&ws, id), None);
    }

    ws.restore(&trashed).expect("restore");
    assert_eq!(run(&mut ws, APPLY).expect("apply").corrected, [trashed]);
}

/// A failed read is not the end of the file: the facts it would give are not taken.
#[test]
fn a_disk_that_fails_is_told_from_a_container_that_says_nothing() {
    struct Failing(Cursor<Vec<u8>>, u64);
    impl Read for Failing {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0.position() >= self.1 {
                return Err(io::Error::other("the disk"));
            }
            self.0.read(buffer)
        }
    }
    impl Seek for Failing {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }

    let whole = clip(1);
    let index = whole.windows(4).position(|name| name == b"moov").unwrap() as u64;
    let error = read_facts(Failing(Cursor::new(whole.clone()), index)).unwrap_err();
    assert_eq!(error.to_string(), "the disk");
    let damaged = read_facts(Cursor::new(without_index(&whole)));
    assert_eq!(damaged.expect("read"), None);
    assert_eq!(read_facts(Cursor::new(whole)).unwrap(), Some(facts()));
}

/// A read is tried again after an interruption, so one is no reason to call a file unreadable.
#[test]
fn an_interrupted_read_is_tried_again() {
    struct Interrupted(Cursor<Vec<u8>>, Arc<Mutex<usize>>);
    impl Read for Interrupted {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let mut left = self.1.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.read(buffer)
        }
    }
    impl Seek for Interrupted {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }

    let left = Arc::new(Mutex::new(1));
    let reader = Interrupted(Cursor::new(clip(1)), Arc::clone(&left));
    assert_eq!(read_facts(reader).expect("read"), Some(facts()));
    assert_eq!(*left.lock().unwrap(), 0, "the read was interrupted");
}

/// An asset that a newer version holds refuses every edit, on every run: it is named, takes nothing
/// of the limit, and the rest is recorded.
#[test]
fn a_refused_video_holds_up_no_other_and_the_limit_counts_what_was_written() {
    let scratch = Scratch::new();
    let mut ws = scratch.workspace();
    let ids: Vec<Uuid> = (0..4)
        .map(|n| import_as_before(&scratch, &mut ws, &format!("{n}.mov"), &clip(n)))
        .collect();
    ws.hold_newer([ids[0]]);

    let limited = RepairRequest {
        apply: true,
        limit: Some(2),
    };
    let first = run(&mut ws, limited).expect("apply");
    assert_eq!(first.corrected, ids[1..3]);
    assert!(first.limit_reached);
    assert_eq!(first.refused.len(), 1);
    assert_eq!(first.refused[0].0, ids[0]);

    let second = run(&mut ws, limited).expect("apply");
    assert_eq!(second.corrected, ids[3..]);
    assert!(!second.limit_reached);
    assert_eq!(video_of(&ws, ids[0]), None);
}

/// A video whose files are in the wrong folder, or in two, is refused by name, and the others are
/// recorded.
#[test]
fn a_video_that_is_not_in_its_folder_holds_up_no_other() {
    for is_twice in [false, true] {
        let scratch = Scratch::new();
        let mut ws = scratch.workspace();
        let ids: Vec<Uuid> = (0..2)
            .map(|n| import_as_before(&scratch, &mut ws, &format!("{n}.mov"), &clip(n)))
            .collect();
        let month = ws.original_path(&ids[0]).expect("an original");
        let month = month.parent().expect("a month").to_path_buf();
        let root = ws.root().to_path_buf();
        drop(ws);
        let elsewhere = root.join("media/holiday");
        std::fs::create_dir(&elsewhere).expect("a folder");
        for entry in std::fs::read_dir(&month).expect("the month") {
            let from = entry.expect("an entry").path();
            let name = from.file_name().expect("a name").to_owned();
            if name
                .to_string_lossy()
                .starts_with(&ids[0].simple().to_string())
            {
                std::fs::copy(&from, elsewhere.join(name)).expect("copy");
                if !is_twice {
                    std::fs::remove_file(&from).expect("remove");
                }
            }
        }
        let mut ws = Workspace::open(&root, b"pw", FAST_KDF).expect("open");
        let request = RepairRequest {
            apply: true,
            limit: None,
        };
        let summary = run(&mut ws, request).expect("apply");
        assert_eq!(summary.corrected, ids[1..]);
        assert_eq!(summary.refused.len(), 1);
        assert_eq!(summary.refused[0].0, ids[0]);
    }
}

/// A video whose sealed metadata went missing under the open library is refused by name, and the
/// others are recorded.
#[test]
fn a_video_without_its_sealed_metadata_holds_up_no_other() {
    let scratch = Scratch::new();
    let mut ws = scratch.workspace();
    let ids: Vec<Uuid> = (0..2)
        .map(|n| import_as_before(&scratch, &mut ws, &format!("{n}.mov"), &clip(n)))
        .collect();
    let original = ws.original_path(&ids[0]).expect("an original");
    let blob = original.with_file_name(format!("{}.metadata.bin", ids[0].simple()));
    std::fs::remove_file(&blob).expect("remove");

    let request = RepairRequest {
        apply: true,
        limit: None,
    };
    let summary = run(&mut ws, request).expect("apply");
    assert_eq!(summary.corrected, ids[1..]);
    assert_eq!(summary.refused.len(), 1);
    assert_eq!(summary.refused[0].0, ids[0]);
    assert!(!blob.exists(), "nothing is written in its place");
}

/// A write that fails for any other reason stops the run there, and what was written stays.
#[test]
fn a_write_that_fails_stops_the_run_and_keeps_what_was_recorded() {
    let scratch = Scratch::new();
    let mut ws = scratch.workspace();
    let ids: Vec<Uuid> = (0..3)
        .map(|n| import_as_before(&scratch, &mut ws, &format!("{n}.mov"), &clip(n)))
        .collect();
    // No file can take the place of a directory.
    let original = ws.original_path(&ids[1]).expect("original");
    let sidecar = original.with_extension("sidecar.cbor");
    std::fs::remove_file(&sidecar).expect("remove");
    std::fs::create_dir(&sidecar).expect("block");

    let error = run(&mut ws, APPLY).expect_err("the second write fails");
    assert!(
        matches!(&error, RepairError::Lifecycle { asset_id, .. } if *asset_id == ids[1]),
        "{error:?}"
    );
    let recorded: Vec<_> = ids.iter().map(|id| video_of(&ws, *id)).collect();
    assert_eq!(recorded, [Some(facts()), None, None]);
    let counts: Vec<_> = ids.iter().map(|id| records(&ws, *id)).collect();
    assert_eq!(counts, [2, 1, 1]);
}

#[test]
fn the_page_and_the_document_name_every_outcome() {
    let id = Uuid::nil();
    let reason = || vec![(id, "why".to_owned())];
    let mut summary = VideoSummary {
        detection: Detection {
            scanned: 8,
            affected: vec![(id, facts())],
            recorded: 2,
            without_facts: 1,
            unreadable: reason(),
            not_on_device: vec![id],
            from_guest: vec![id],
            trashed: vec![id],
        },
        ..Default::default()
    };
    let page = render(&summary);
    for part in [
        "Dry run",
        "hvc1, 30000/1001 fps, 3004 ms",
        "could not be read (why)",
        "1 affected, 0 recorded now, 2 recorded before, 1 whose file says nothing, 1 unreadable, \
         1 not on this device, 1 from an upload link, 1 in trash",
    ] {
        assert!(page.contains(part), "{part} in {page}");
    }
    assert!(!page.contains(NOTHING_TO_RECORD), "{page}");

    summary.applied = true;
    summary.corrected = vec![id];
    summary.refused = reason();
    summary.limit_reached = true;
    let page = render(&summary);
    for part in [": recorded", "could not be changed (why)", "--limit"] {
        assert!(page.contains(part), "{part} in {page}");
    }
    assert!(!page.contains("Dry run"), "{page}");
    let failed = serde_json::json!([{ "asset_id": id, "error": "why" }]);
    let expected = serde_json::json!({
        "applied": true,
        "scanned": 8,
        "already_recorded": 2,
        "without_facts": 1,
        "affected": [{
            "asset_id": id,
            "video": { "codec": "hvc1", "frame_rate": [30_000, 1001], "duration_ms": 3_004 },
        }],
        "unreadable": failed,
        "not_on_device": [id],
        "from_guest": [id],
        "in_trash": [id],
        "corrected": [id],
        "refused": failed,
        "limit_reached": true,
    });
    assert_eq!(serde_json::to_value(&summary).unwrap(), expected);
    assert!(render(&VideoSummary::default()).contains(NOTHING_TO_RECORD));
}
