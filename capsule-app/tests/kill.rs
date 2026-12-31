//! A flag or a star shown as saved is on disk, whatever happens to the process next.
//!
//! The test runs its own binary again as a client that culls without end, and kills it with
//! `SIGKILL` in the middle: no destructor runs and no buffer is written. What that client had said
//! was saved must be there when the library is opened again.
#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "the helpers of a test")]

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use capsule_app::catalogue::{Catalogue, View};
use capsule_app::pass::{CullingPass, Give, Grade, Photo};
use capsule_app::session::{Event, Import, Session};
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::sidecar::CullFlag;
use capsule_library::import::ImportProgressEvent;
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;
use uuid::Uuid;

/// The library, and after a line break the folder to import meanwhile, if any.
const CHILD: &str = "CAPSULE_TEST_CULL_CHILD";
const PHOTOS: usize = 4;
const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn photo(folder: &Path, name: &str) -> std::path::PathBuf {
    let path = folder.join(name);
    std::fs::write(&path, [b"\xFF\xD8\xFF\xD9 ", name.as_bytes()].concat()).unwrap();
    path
}

/// The verdict that follows `writes` others on a photo: a flag, then stars, then the other flag, and
/// so on. Each changes it.
fn next(writes: usize) -> Give {
    let round = writes / 2;
    match writes % 2 {
        0 if round.is_multiple_of(2) => CullFlag::Pick.into(),
        0 => CullFlag::Reject.into(),
        _ => Give::Stars(u8::try_from(round % 5 + 1).unwrap()),
    }
}

/// What a photo has after `writes` verdicts.
fn after(writes: usize) -> Grade {
    let from = writes.saturating_sub(2);
    (from..writes).fold(Grade::default(), |grade, at| grade.with(next(at)))
}

/// The client that is killed. Does nothing unless [`run_and_kill`] started it.
#[test]
fn child_culls_until_it_is_killed() {
    let Ok(dirs) = std::env::var(CHILD) else {
        return;
    };
    let (library, folder) = dirs.split_once('\n').unwrap();
    let ws = Workspace::open(Path::new(library), b"pw", FAST).unwrap();
    let catalogue = Catalogue::read(&ws);
    let page = catalogue.page(View::Pass, 0, PHOTOS);
    let mut pass = CullingPass::new(page.entries.into_iter().map(Photo::from));

    let (heard, events) = mpsc::channel();
    let session = Session::start(ws, move |event| {
        if let Event::Saved { stored, .. } = &event {
            for photo in stored {
                println!("SAVED {}", photo.asset_id);
            }
        }
        if let Event::ImportProgress(ImportProgressEvent::CandidateCompleted { .. }) = &event {
            println!("IMPORTED");
        }
        std::io::stdout().flush().unwrap();
        let _ = heard.send(event);
    });
    let session = session.unwrap();
    if !folder.is_empty() {
        let sources = vec![folder.into()];
        let import = Import {
            sources,
            ..Import::default()
        };
        session.import(import).unwrap();
    }
    for round in 0.. {
        while pass.go_previous() {}
        for _ in 0..PHOTOS {
            let verdict = pass.verdict(next(round)).unwrap();
            session.flag(verdict, false).unwrap();
        }
        // A round ahead of what is saved, so that writes are always on their way.
        while pass.unsaved() > PHOTOS {
            match events.recv().unwrap() {
                Event::Saved { serial, stored, .. } => pass.settle(serial, &stored),
                Event::NotSaved { error, .. } => panic!("{error}"),
                _ => {}
            }
        }
    }
}

/// Cull in another process until `enough` of its lines were read, kill it, and compare.
fn run_and_kill(files: usize, enough: impl Fn(usize, usize) -> bool) {
    let scratch = TempDir::new().unwrap();
    let library = scratch.path().join("library");
    let folder = scratch.path().join("new");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let mut ws = Workspace::create_with_params(&library, b"pw", FAST).unwrap();
    let album = ws.default_album_id();
    ws.create_album_with_id(album, "Imports").unwrap();
    let ids: Vec<Uuid> = (0..PHOTOS)
        .map(|n| {
            let source = photo(scratch.path(), &format!("held-{n}.jpg"));
            ws.import_asset(album, &source).unwrap()
        })
        .collect();
    let records = |ws: &Workspace, id: &Uuid| ws.asset(id).unwrap().chain.records().len();
    let fresh: Vec<usize> = ids.iter().map(|id| records(&ws, id)).collect();
    drop(ws);
    for n in 0..files {
        photo(&folder, &format!("new-{n}.jpg"));
    }
    let folder = if files == 0 { Path::new("") } else { &folder };

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_culls_until_it_is_killed", "--nocapture"])
        .env(
            CHILD,
            format!("{}\n{}", library.display(), folder.display()),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut saved: HashMap<Uuid, usize> = HashMap::new();
    let (mut flags, mut imported, mut killed) = (0, 0, false);
    // What it said before it died is read to the end: that counts too.
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        // The harness writes the name of the test in front of the first line.
        if let Some((_, id)) = line.split_once("SAVED ")
            && let Ok(id) = id.parse()
        {
            *saved.entry(id).or_default() += 1;
            flags += 1;
        }
        imported += usize::from(line.contains("IMPORTED"));
        if !killed && enough(flags, imported) {
            child.kill().unwrap();
            killed = true;
        }
    }
    let status = child.wait().unwrap();
    assert!(killed && !status.success(), "it ended by itself: {status}");

    let ws = Workspace::open(&library, b"pw", FAST).unwrap();
    for (id, fresh) in ids.iter().zip(fresh) {
        let written = records(&ws, id) - fresh;
        let said = saved.get(id).copied().unwrap_or_default();
        assert!(
            said > 0 && written >= said,
            "{written} written, {said} said"
        );
        let stars = ws.asset(id).unwrap().sidecar.rating.get().copied();
        let held = Grade {
            flag: ws.cull_flag(id),
            stars: stars.unwrap_or_default(),
        };
        assert_eq!(held, after(written), "the last one written");
    }
    if files > 0 {
        assert!(ws.asset_ids().len() > PHOTOS, "the import had begun");
        assert!(imported < files, "the import was still running");
    }
}

#[test]
fn every_flag_said_to_be_saved_survives_a_kill() {
    run_and_kill(0, |flags, _| flags >= 5 * PHOTOS);
}

#[test]
fn so_does_every_flag_saved_while_an_import_runs() {
    run_and_kill(300, |flags, imported| flags >= 3 * PHOTOS && imported >= 3);
}
