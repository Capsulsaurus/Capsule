use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::{ImportMode, MemberRole, StackType};
use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_jpeg, iphone_mov};
use capsule_core::sidecar::sidecar_v1::StackRole;
use capsule_core::sidecar::{CaptureSource, CullFlag};
use tempfile::TempDir;
use uuid::Uuid;

use super::space::{PREVIEW_ESTIMATE, preview_estimate};
use super::*;
use crate::import::archive::SourceFile;
use crate::import::folders::FolderAlbums;
use crate::import::importers::ExtractedMetadata;
use crate::import::planner::{ImportConfig, plan};
use crate::import::progress::JoinKind;
use crate::import::roots::SourceGone;
use crate::import::scanner::scan;
use crate::import::steady::faults;
use crate::library::LibraryGone;
use crate::lifecycle::{BulkVerb, Previews, SignedImportOptions, Unwritable};

fn noop_event(_: ImportProgressEvent) {}

/// A workspace with fast Argon2 params + its default album created, so imports have a signed
/// destination (the executor resolves an unbound context to the derived de facto album).
pub(crate) fn signed_workspace(dir: &Path) -> Workspace {
    let mut ws = Workspace::create_with_params(
        dir,
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    ws
}

/// **The no-codec contract.** An original whose format has no codec in this
/// build is imported as a signed, encrypted, verifiable asset — it simply arrives without a
/// thumbnail, and the run summary says so.
///
/// **The distinction is observable.** With `capsule_core::media` on `rawshift-image` the two
/// files below are told apart, and for the reason that matters rather than by extension:
/// `iphone.heic` is a format Capsule *recognises and cannot decode* (an expected,
/// backfillable gap), while `snap.jpg` is a format it can decode whose bytes are not a JPEG
/// (a real problem). Both still land as signed, encrypted, self-verifying backups, which is
/// the half that would be worst to lose.
#[test]
fn originals_with_no_codec_are_still_imported_and_signed() {
    use crate::lifecycle::DerivativeStatus;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    // A real ISO-BMFF `ftyp heic` header, so the classification rests on the **bytes** —
    // which is what the doc above claims. `b"fake heic bytes"` carried no `ftyp` and
    // silently exercised the extension fallback instead.
    let mut heic = vec![0, 0, 0, 0x20];
    heic.extend_from_slice(b"ftypheic");
    heic.extend_from_slice(&[0; 16]);
    fs::write(src.path().join("iphone.heic"), &heic).unwrap();
    fs::write(src.path().join("snap.jpg"), b"not really a jpeg").unwrap();

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();

    // Admission is untouched by codec coverage.
    assert_eq!(plan_result.counts.to_import, 2);
    assert_eq!(plan_result.counts.errors, 0);

    let token = CancellationToken::new();
    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();

    assert_eq!(summary.imported_count(), 2, "both originals are backed up");
    assert_eq!(
        summary.deferred_derivative_count(),
        1,
        "the HEIC is an expected codec deferral"
    );
    assert_eq!(
        summary.decode_failed_count(),
        1,
        "the .jpg is a format we do decode, failing on these bytes — a real problem"
    );
    assert_eq!(
        summary.deferred_format_count(),
        0,
        "nothing decoded, so no per-format variant was even attempted"
    );

    // Reported per file rather than only in aggregate, so a caller reads the reason for the
    // file in front of it.
    for (path, outcome) in &summary.outcomes {
        let ImportOutcome::Imported { derivatives, .. } = outcome else {
            panic!("{} should have imported, got {outcome:?}", path.display());
        };
        let expected = if path.extension().is_some_and(|e| e == "heic") {
            DerivativeStatus::DeferredNoCodec
        } else {
            DerivativeStatus::DecodeFailed
        };
        assert_eq!(*derivatives, expected, "for {}", path.display());
    }

    // Both land on the signed path and self-verify — a missing thumbnail is not a missing
    // backup.
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 2);
    for id in &ids {
        assert_eq!(ws.verify(id).unwrap(), VerifyOutcome::Accept);
    }
}

/// A RAW-only candidate — no same-stem JPEG to fall back on — still lands as a signed,
/// self-verifying original even when no derivative can be made from it, which is why this
/// needs pinning: the archive is the whole point, the derivative is a bonus.
///
/// ARW decodes in this build (issue #589), so the deferral here is not "RAW has no decoder".
/// A Sony ARW is a TIFF container, so its *header* says TIFF and only the extension names
/// the family. This fixture is not a real ARW, so its classification rests on the extension
/// fallback, and its `DeferredNoCodec` outcome rests on `rawshift-image` reporting these
/// non-TIFF bytes as `RawError::Unsupported`, which the media layer maps to
/// `MediaError::UnsupportedFormat` rather than a decode failure.
#[test]
fn raw_only_candidate_lands_as_a_signed_original() {
    use crate::lifecycle::DerivativeStatus;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    fs::write(src.path().join("shot.ARW"), b"fake sony raw bytes").unwrap();

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    assert_eq!(plan_result.counts.to_import, 1);
    assert_eq!(plan_result.counts.errors, 0);

    let token = CancellationToken::new();
    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();

    assert_eq!(summary.imported_count(), 1);
    assert_eq!(summary.deferred_derivative_count(), 1);
    assert_eq!(summary.decode_failed_count(), 0);
    assert!(matches!(
        summary.outcomes[0].1,
        ImportOutcome::Imported {
            derivatives: DerivativeStatus::DeferredNoCodec,
            deferred_formats: 0,
            ..
        }
    ));

    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 1);
    assert_eq!(ws.verify(&ids[0]).unwrap(), VerifyOutcome::Accept);
}

#[test]
fn single_file_import_is_verify_asset_accepting() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    fs::write(src.path().join("test.jpg"), b"fake jpeg content for test").unwrap();

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    assert_eq!(plan_result.counts.to_import, 1);

    let token = CancellationToken::new();
    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();
    assert_eq!(summary.imported_count(), 1);

    // The imported asset lands on the signed path and self-verifies through the chokepoint.
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 1);
    assert_eq!(ws.verify(&ids[0]).unwrap(), VerifyOutcome::Accept);

    // The queryable index has exactly one visible row.
    assert_eq!(ws.db().query_timeline(0, 100).unwrap().len(), 1);
}

/// Run a Move-mode import of `src` into a fresh signed library at `lib`.
fn move_import(src: &Path, lib: &Path) -> (Workspace, ImportExecutionSummary) {
    let mut ws = signed_workspace(lib);
    let scan_result = scan(&[src.to_path_buf()]).unwrap();
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();
    (ws, summary)
}

/// Invariant 7: the local commit is not custody, so a Move import keeps every source and
/// reports which asset holds it, for the caller to release through the server gate.
#[test]
fn move_mode_keeps_the_source_until_the_server_holds_it() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let photo = src.path().join("move_me.jpg");
    fs::write(&photo, b"jpeg to move").unwrap();

    let (ws, summary) = move_import(src.path(), lib_dir.path());

    assert_eq!(
        fs::read(&photo).unwrap(),
        b"jpeg to move",
        "the local commit alone never deletes a Move source"
    );
    let ids = ws.asset_ids();
    assert_eq!(ws.verify(&ids[0]).unwrap(), VerifyOutcome::Accept);
    assert_eq!(summary.held_sources(), vec![(photo, ids[0])]);
}

/// A re-run over sources the first run kept finds them as duplicates and still names the
/// asset that holds each, so the release can run then.
#[test]
fn a_rerun_lists_kept_sources_as_held_by_their_existing_asset() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let photo = src.path().join("kept.jpg");
    fs::write(&photo, b"kept by the first run").unwrap();
    let (mut ws, first) = move_import(src.path(), lib_dir.path());
    let asset = first.held_sources()[0].1;

    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let again = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();

    assert_eq!(again.duplicate_count(), 1);
    assert_eq!(again.held_sources(), vec![(photo, asset)]);
}

// ── One read of the source ───────────────────────────────────────────────────

/// Pipeline R1: from the scan to the last commit each file is read once, whatever becomes of it: a
/// photo that is decoded, a TIFF whose EXIF can be anywhere, the members of a stack, copies in the
/// source, and files the library held before. Nothing stays in staging.
#[test]
fn an_import_reads_each_source_file_once() {
    use crate::lifecycle::derivative_fixtures::jpeg;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let photo = jpeg(640, 480, None);
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    tiff.resize(600_000, 7);
    let clip = vec![3; 700_000];
    let files: [(&str, &[u8]); 7] = [
        ("photo.jpg", &photo),
        ("photo.arw", &tiff),
        ("photo.xmp", b"<x:xmpmeta/>"),
        ("backup/photo.jpg", &photo),
        ("backup/photo.arw", &tiff),
        ("scan.tiff", &tiff[..500_000]),
        ("clip.mkv", &clip),
    ];
    write_files(src.path(), &files);
    let read = || -> Vec<(&str, u64)> {
        let of =
            |(name, _): &(&'static str, &[u8])| (*name, faults::bytes_read(&src.path().join(name)));
        files.iter().map(of).collect()
    };
    let once = |times: u64| -> Vec<(&str, u64)> {
        let sizes = files.iter();
        sizes
            .map(|(name, b)| (*name, times * b.len() as u64))
            .collect()
    };
    let staging = lib_dir.path().join(".library/staging");
    let mut ws = signed_workspace(lib_dir.path());

    let first = import_all(&mut ws, src.path());
    assert_eq!((first.imported_count(), first.duplicate_count()), (5, 2));
    assert_eq!(read(), once(1));
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);

    let again = import_all(&mut ws, src.path());
    assert_eq!((again.imported_count(), again.duplicate_count()), (0, 7));
    assert_eq!(read(), once(2), "once for each run");
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
}

/// `count` files of `len` bytes or a little less, no two alike, and a run over them within `limits`. `on_event` is
/// also given how many bytes are in staging. Only files that are `alike` are of one size, so that
/// each may be a copy of the others. The library's volume has `free` bytes, or what it has.
fn import_within(
    limits: Limits,
    free: Option<u64>,
    count: u8,
    len: usize,
    alike: bool,
    on_event: impl Fn(u64, &[PathBuf]),
) {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    if let Some(free) = free {
        crate::library::space::room::say(lib_dir.path(), free);
    }
    for n in 0..count {
        fs::write(
            src.path().join(format!("{n:02}.bin")),
            vec![n + 1; if alike { len } else { len - usize::from(n) }],
        )
        .unwrap();
    }
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig::default();
    let planned = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let order: Vec<PathBuf> = planned
        .actions
        .iter()
        .map(|(candidate, _)| candidate.primary_path().clone())
        .collect();
    let staging = lib_dir.path().join(".library/staging");
    let summary = execute_batched(
        &planned,
        &mut ws,
        &config,
        &SourceMetadataIndex::empty(),
        |event| {
            if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
                let staged = fs::read_dir(&staging).into_iter().flatten().flatten();
                // One can be renamed between the listing and the look at it.
                let sizes = staged.filter_map(|file| Some(file.metadata().ok()?.len()));
                on_event(sizes.sum(), &order);
            }
        },
        &CancellationToken::new(),
        IMPORT_BATCH_SIZE,
        limits,
        &mut (),
    )
    .unwrap();
    assert_eq!(summary.imported_count(), usize::from(count));
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
}

/// Pipeline R3: what is read ahead stays within the staging limit and a quarter of the free space,
/// and the file in turn does not wait for room.
#[test]
fn staging_is_bounded() {
    let limits = |staging| Limits {
        threads: 8,
        memory: u64::MAX,
        staging,
    };
    let cases = [
        (0, None, 1000),
        (2500, None, 3000),
        (u64::MAX, Some(10_000), 3000),
    ];
    for (staging, free, most) in cases {
        import_within(limits(staging), free, 20, 1000, true, |staged, _| {
            assert!(
                staged <= most,
                "{staged} bytes staged with room for {staging} and {free:?} free"
            );
        });
    }
}

/// Pipeline R2: the first file is in the library while the last is still unread.
#[test]
fn the_import_starts_before_the_source_is_read_whole() {
    let limits = Limits {
        threads: 1,
        memory: u64::MAX,
        staging: u64::MAX,
    };
    let first = std::cell::Cell::new(true);
    import_within(limits, None, 12, 1000, false, |_, order| {
        if first.replace(false) {
            let len = fs::metadata(&order[0]).unwrap().len();
            assert_eq!(faults::bytes_read(&order[0]), len);
            assert_eq!(faults::bytes_read(&order[11]), 0);
        }
    });
}

/// The child half of [`a_kill_leaves_nothing_in_staging`]: it stops during the first file, with
/// others staged, until it is killed.
#[test]
fn staging_child_waits_to_be_killed() {
    let Ok(dirs) = std::env::var("CAPSULE_TEST_STAGING_CHILD") else {
        return;
    };
    let (src, lib) = dirs.split_once('\n').expect("source and library dirs");
    let mut ws = signed_workspace(Path::new(lib));
    let staging = Path::new(lib).join(".library/staging");
    let config = ImportConfig::default();
    let planned = plan(&scan(&[src.into()]).unwrap(), ws.db(), &config).unwrap();
    let wait = |event| {
        if matches!(
            event,
            ImportProgressEvent::CandidateStarted { index: 1, .. }
        ) {
            while fs::read_dir(&staging).map_or(0, Iterator::count) == 0 {
                std::thread::yield_now();
            }
            println!("CAPSULE-STAGING-READY");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
    };
    execute(&planned, &mut ws, &config, wait, &CancellationToken::new()).unwrap();
}

/// Pipeline R4: a process killed with files in staging leaves none there after the next open, and
/// the next run imports what is missing.
#[cfg(unix)]
#[test]
fn a_kill_leaves_nothing_in_staging() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    for n in 0..6_u8 {
        fs::write(src.path().join(format!("{n}.bin")), [n + 1; 100]).unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "import::executor::tests::staging_child_waits_to_be_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "CAPSULE_TEST_STAGING_CHILD",
            format!("{}\n{}", src.path().display(), lib_dir.path().display()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let ready = stdout
        .lines()
        .map_while(std::result::Result::ok)
        .any(|line| line.contains("CAPSULE-STAGING-READY"));
    assert!(ready, "the child never came to its second file");
    child.kill().unwrap();
    child.wait().unwrap();
    let staging = lib_dir.path().join(".library/staging");
    assert_ne!(fs::read_dir(&staging).unwrap().count(), 0);

    let kdf = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::open(lib_dir.path(), b"passphrase", kdf).unwrap();
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    let summary = import_all(&mut ws, src.path());
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (5, 1)
    );
}

/// The child half of [`sigkill_after_the_library_write_loses_neither_copy`]: run only when
/// that test re-executes this binary with `CAPSULE_TEST_SIGKILL_CHILD` naming the source
/// and library directories. It imports in Move mode, says so on stdout, then blocks on stdin
/// — the point between the library write and any source release — until it is killed.
#[test]
fn sigkill_child_imports_then_waits_to_be_killed() {
    let Ok(dirs) = std::env::var("CAPSULE_TEST_SIGKILL_CHILD") else {
        return;
    };
    let (src, lib) = dirs.split_once('\n').expect("source and library dirs");
    let (_ws, summary) = move_import(Path::new(src), Path::new(lib));
    assert_eq!(summary.imported_count(), 1);
    println!("CAPSULE-SIGKILL-READY");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

/// The issue's crash case: a process SIGKILLed between the library write and the source
/// delete never loses both copies. The child is this test binary, re-executed to run
/// [`sigkill_child_imports_then_waits_to_be_killed`], and killed with `SIGKILL` once it has
/// written the library — so nothing in it gets to run a destructor or flush a buffer. The
/// source must be intact, and a fresh process must open the library and verify the asset.
#[cfg(unix)]
#[test]
fn sigkill_after_the_library_write_loses_neither_copy() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};

    if std::env::var_os("CAPSULE_TEST_SIGKILL_CHILD").is_some() {
        return;
    }
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let photo = src.path().join("only_copy.jpg");
    fs::write(&photo, b"bytes that exist nowhere else").unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "import::executor::tests::sigkill_child_imports_then_waits_to_be_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "CAPSULE_TEST_SIGKILL_CHILD",
            format!("{}\n{}", src.path().display(), lib_dir.path().display()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let ready = stdout
        .lines()
        .map_while(std::result::Result::ok)
        .any(|line| line.contains("CAPSULE-SIGKILL-READY"));
    assert!(ready, "the child never reached the post-write point");
    // `Child::kill` is SIGKILL on Unix.
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "the child was killed, not finished");

    assert_eq!(
        fs::read(&photo).unwrap(),
        b"bytes that exist nowhere else",
        "the source survives the kill"
    );
    let ws = Workspace::open(
        lib_dir.path(),
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let ids = ws.asset_ids();
    assert_eq!(ids.len(), 1, "the library copy survives the kill");
    assert_eq!(ws.verify(&ids[0]).unwrap(), VerifyOutcome::Accept);
}

#[test]
fn cancellation_stops_execution() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    for i in 0..3 {
        fs::write(
            src.path().join(format!("photo_{i}.jpg")),
            format!("content_{i}").as_bytes(),
        )
        .unwrap();
    }

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();

    let token = CancellationToken::new();
    token.cancel(); // Cancel before starting.

    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();
    assert_eq!(
        summary.outcomes.len(),
        0,
        "no files imported after immediate cancellation"
    );
    assert_eq!(ws.asset_ids().len(), 0);
}

#[test]
fn raw_jpeg_stack_import_hides_secondary() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    fs::write(src.path().join("img_0001.jpg"), b"jpeg content").unwrap();
    fs::write(src.path().join("img_0001.ARW"), b"raw content").unwrap();

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    assert_eq!(
        scan_result.candidates.len(),
        1,
        "should form a single stack candidate"
    );

    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let summary = execute(&plan_result, &mut ws, &config, noop_event, &token).unwrap();

    assert_eq!(summary.imported_count(), 2, "both RAW and JPEG imported");
    // Both members verify on the signed path.
    for id in ws.asset_ids() {
        assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    }
    // Only the primary is visible in the timeline (the RAW is stack-hidden).
    assert_eq!(
        ws.db().query_timeline(0, 100).unwrap().len(),
        1,
        "only the primary member is visible"
    );

    // The grouping is *durable* — every member carries the signed `stack_membership`
    // register, sharing one stack id, with exactly one primary, rather than only index
    // columns.
    let mut stack_ids = Vec::new();
    let mut primaries = 0;
    for id in ws.asset_ids() {
        let membership = ws
            .asset(&id)
            .unwrap()
            .sidecar
            .stack_membership
            .get()
            .and_then(Option::as_ref)
            .expect("the executor wrote the stack register")
            .clone();
        assert_eq!(membership.stack_type, StackType::RawJpeg);
        primaries += usize::from(membership.role == StackRole::Primary);
        stack_ids.push(membership.stack_id);
    }
    assert_eq!(primaries, 1, "exactly one member represents the stack");
    stack_ids.dedup();
    assert_eq!(stack_ids.len(), 1, "both members share one stack id");
}

// ── Catalog batching ─────────────────────────────────────────────────────────

/// What another connection to the catalog sees — only committed rows.
fn committed(lib: &Path, table: &str) -> i64 {
    rusqlite::Connection::open(lib.join("index/library.sqlite"))
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// **The catalog commits once per batch, and before any source can be released.** With a
/// batch of two over three files, a second connection sees nothing while the first batch is
/// open, both of its rows once the second batch starts, and every row by the time `execute`
/// returns — which is the earliest a caller can release a Move source, and the executor
/// itself has released none.
#[test]
fn the_catalog_commits_per_batch_and_before_execute_returns() {
    use std::cell::RefCell;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut sources = Vec::new();
    for i in 0..3 {
        let path = src.path().join(format!("photo_{i}.jpg"));
        fs::write(&path, format!("batched content {i}").as_bytes()).unwrap();
        sources.push(path);
    }

    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    assert_eq!(plan_result.actions.len(), 3);

    let seen_at_start = RefCell::new(Vec::new());
    let lib = lib_dir.path().to_path_buf();
    let summary = execute_batched(
        &plan_result,
        &mut ws,
        &config,
        &SourceMetadataIndex::empty(),
        |event| {
            if let ImportProgressEvent::CandidateStarted { index, .. } = event {
                seen_at_start
                    .borrow_mut()
                    .push((index, committed(&lib, "assets")));
            }
        },
        &CancellationToken::new(),
        2,
        Limits::default(),
        &mut (),
    )
    .unwrap();

    assert_eq!(summary.imported_count(), 3);
    assert_eq!(
        seen_at_start.into_inner(),
        vec![(0, 0), (1, 0), (2, 2)],
        "rows become visible only when their batch commits"
    );
    assert_eq!(
        committed(lib_dir.path(), "assets"),
        3,
        "every batch has committed when execute returns"
    );
    assert!(!ws.db().in_transaction());
    for source in &sources {
        assert!(source.exists(), "the executor releases no Move source");
    }
    assert_eq!(summary.held_sources().len(), 3);
}

/// Rejects each asset of the library once, between candidates, and notes what it found.
#[derive(Default)]
struct RejectAsImported {
    flagged: Vec<Uuid>,
    /// Whether a catalog transaction was open, and the rows another connection saw, each time.
    found: Vec<(bool, i64)>,
    lib: PathBuf,
}

impl Interlude for RejectAsImported {
    fn waiting(&mut self) -> bool {
        true
    }

    fn serve(&mut self, ws: &mut Workspace) {
        for id in ws.asset_ids() {
            if !self.flagged.contains(&id) {
                ws.set_cull(&id, CullFlag::Reject).unwrap();
                self.flagged.push(id);
            }
        }
        let seen = committed(&self.lib, "assets");
        self.found.push((ws.db().in_transaction(), seen));
    }
}

/// The owner of the workspace edits it during an import: between any two candidates, outside the
/// catalog's transaction, and every file is still imported once.
#[test]
fn the_workspace_is_lent_out_between_candidates() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    for i in 0..4 {
        let path = src.path().join(format!("photo_{i}.jpg"));
        fs::write(&path, format!("lent out {i}").as_bytes()).unwrap();
    }
    let mut ws = signed_workspace(lib_dir.path());
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();
    let mut interlude = RejectAsImported {
        lib: lib_dir.path().to_path_buf(),
        ..Default::default()
    };

    let summary = execute_beside(
        &plan_result,
        &mut ws,
        &config,
        &SourceMetadataIndex::empty(),
        noop_event,
        &CancellationToken::new(),
        &mut interlude,
    )
    .unwrap();

    assert_eq!(summary.imported_count(), 4);
    assert_eq!(ws.asset_ids().len(), 4);
    assert_eq!(
        interlude.found,
        [(false, 0), (false, 1), (false, 2), (false, 3)],
        "what was imported so far is committed, and no transaction is open"
    );
    drop(ws);
    let kdf = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let ws = Workspace::open(lib_dir.path(), b"passphrase", kdf).unwrap();
    assert_eq!(ws.assets_by_cull(CullFlag::Reject), interlude.flagged);
    assert_eq!(
        interlude.flagged.len(),
        3,
        "the last one came after the last interlude"
    );
}

/// **A failure inside a batch does not cost the batch its committed rows.** The stack write
/// is refused after both members are imported and indexed; `execute` fails, but the members'
/// rows — whose bundles are durable — are committed, and the half-written stack is not.
#[test]
fn a_failed_stack_write_keeps_its_members_indexed() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    fs::write(src.path().join("img_0001.jpg"), b"jpeg content").unwrap();
    fs::write(src.path().join("img_0001.ARW"), b"raw content").unwrap();

    let mut ws = signed_workspace(lib_dir.path());
    ws.db()
        .connection()
        .execute_batch(
            "CREATE TRIGGER refuse_stacks BEFORE INSERT ON stack_members
             BEGIN SELECT RAISE(ABORT, 'injected stack failure'); END;",
        )
        .unwrap();
    let scan_result = scan(&[src.path().to_path_buf()]).unwrap();
    let config = ImportConfig::default();
    let plan_result = plan(&scan_result, ws.db(), &config).unwrap();

    let result = execute(
        &plan_result,
        &mut ws,
        &config,
        noop_event,
        &CancellationToken::new(),
    );

    assert!(result.is_err(), "the stack write failed the run");
    assert!(!ws.db().in_transaction(), "the batch was still closed");
    assert_eq!(
        committed(lib_dir.path(), "assets"),
        2,
        "both members' rows committed despite the failure"
    );
    assert_eq!(
        committed(lib_dir.path(), "asset_stacks"),
        0,
        "the stack row rolled back with its refused members"
    );
}

/// Import everything under `src` into `ws`.
pub(crate) fn import_all(ws: &mut Workspace, src: &Path) -> ImportExecutionSummary {
    let config = ImportConfig::default();
    let plan_result = plan(&scan(&[src.to_path_buf()]).unwrap(), ws.db(), &config).unwrap();
    execute(
        &plan_result,
        ws,
        &config,
        noop_event,
        &CancellationToken::new(),
    )
    .unwrap()
}

/// **A new file is never skipped because the file beside it is known** (pipeline P3), whichever
/// of the pair the library holds, and the pair still becomes the stack a single import makes.
#[test]
fn a_new_file_beside_a_held_one_is_imported_and_stacked_with_it() {
    for (first, second) in [
        ("img_0001.jpg", "img_0001.ARW"),
        ("img_0001.ARW", "img_0001.jpg"),
    ] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib_dir.path());

        fs::write(src.path().join(first), first.as_bytes()).unwrap();
        assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
        let held = ws.asset_ids()[0];

        fs::write(src.path().join(second), second.as_bytes()).unwrap();
        let summary = import_all(&mut ws, src.path());
        assert_eq!(summary.imported_count(), 1, "{second} is new");
        assert_eq!(summary.duplicate_count(), 1, "{first} is held");
        assert!(summary.outcomes.iter().any(|(path, outcome)| {
            path.ends_with(first)
                && matches!(outcome, ImportOutcome::DuplicateSkipped { existing_uuid }
                    if *existing_uuid == held.to_string())
        }));

        // One stack of two whose visible member is the JPEG, as one import would have made it.
        assert_eq!(ws.asset_ids().len(), 2);
        let visible = ws.db().query_timeline(0, 10).unwrap();
        assert_eq!(visible.len(), 1, "{second} joined the stack");
        let jpeg = capsule_core::crypto::hash::hash_bytes(b"img_0001.jpg").to_hex();
        assert_eq!(visible[0].hash_sha256, jpeg);
        let stack = visible[0].stack_id.clone().expect("a stack");
        assert_eq!(ws.db().list_stack_members(&stack).unwrap().len(), 2);
        for id in ws.asset_ids() {
            assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
        }

        // A third run finds every member held.
        let again = import_all(&mut ws, src.path());
        assert_eq!((again.imported_count(), again.duplicate_count()), (0, 2));
    }
}

/// Whoever hid a photo has not hidden the file that comes later: it was shown, and shared and exported,
/// with the same picture. The JPEG would even stand for the stack in the timeline.
#[test]
fn a_file_that_joins_a_hidden_photo_is_hidden_with_it() {
    for (first, later) in [
        (&["a.jpg"][..], "a.arw"),
        (&["a.arw"], "a.jpg"),
        (&["a.arw", "a.jpg"], "a.heic"),
        (&["a.arw", "a.heic"], "a.jpg"),
    ] {
        let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = signed_workspace(lib_dir.path());
        for name in first {
            write_files(src.path(), &[(name, name.as_bytes())]);
        }
        import_all(&mut ws, src.path());
        let hidden = ws.asset_ids();
        ws.apply_bulk(&hidden, BulkVerb::Hide, false).unwrap();

        write_files(src.path(), &[(later, later.as_bytes())]);
        assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
        assert_eq!(ws.asset_ids().len(), first.len() + 1);
        for id in ws.asset_ids() {
            let marked = ws.asset(&id).unwrap().sidecar.hidden.get();
            assert_eq!(marked, Some(&true), "{first:?}, then {later}");
            assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
        }
        assert!(ws.db().query_timeline(0, 10).unwrap().is_empty(), "{later}");

        // It comes back with the stack.
        ws.apply_bulk(&hidden, BulkVerb::Unhide, false).unwrap();
        assert!(ws.asset_ids().iter().all(|id| !ws.is_hidden(id)));
        assert_eq!(ws.db().query_timeline(0, 10).unwrap().len(), 1);
    }
}

/// A new member joins the stack the held ones are already in, behind its representative.
#[test]
fn a_third_file_joins_the_stack_the_held_pair_is_in() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    fs::write(src.path().join("a.jpg"), b"jpeg").unwrap();
    fs::write(src.path().join("a.arw"), b"raw").unwrap();
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 2);
    let before = ws.db().query_timeline(0, 10).unwrap();

    fs::write(src.path().join("a.heic"), b"heic").unwrap();
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
    let after = ws.db().query_timeline(0, 10).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].uuid, before[0].uuid, "the cover did not change");
    let stack = after[0].stack_id.clone().unwrap();
    assert_eq!(ws.db().list_stack_members(&stack).unwrap().len(), 3);
}

/// A member in the trash keeps its place, so that it can take it again, and the next one is
/// numbered after it.
#[test]
fn a_new_file_joins_a_stack_whose_last_member_is_in_the_trash() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    fs::write(src.path().join("a.jpg"), b"jpeg").unwrap();
    fs::write(src.path().join("a.arw"), b"raw").unwrap();
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 2);
    let stack = ws.db().query_timeline(0, 10).unwrap()[0]
        .stack_id
        .clone()
        .unwrap();
    let last = ws.db().list_stack_members(&stack).unwrap().pop().unwrap();
    let last = Uuid::parse_str(&last.asset_id).unwrap();
    ws.soft_delete(&last, 30).unwrap();

    fs::write(src.path().join("a.heic"), b"heic").unwrap();
    fs::write(src.path().join("z.jpg"), b"after it").unwrap();
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 2);
    ws.restore(&last).unwrap();
    let members = ws.db().list_stack_members(&stack).unwrap();
    let orders: std::collections::BTreeSet<_> = members.iter().map(|m| m.sequence_order).collect();
    assert_eq!((members.len(), orders.len()), (3, 3), "{members:?}");
}

/// A trashed photo is still a duplicate of itself, but a new file never hides behind it.
#[test]
fn a_new_file_never_stacks_behind_a_trashed_one() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    fs::write(src.path().join("a.jpg"), b"jpeg").unwrap();
    import_all(&mut ws, src.path());
    let jpeg = ws.asset_ids()[0];
    ws.soft_delete(&jpeg, 30).unwrap();

    fs::write(src.path().join("a.arw"), b"raw").unwrap();
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
    assert_eq!(ws.db().query_timeline(0, 10).unwrap().len(), 1);
}

/// Write `files` under `dir`, making their folders.
pub(crate) fn write_files(dir: &Path, files: &[(&str, &[u8])]) {
    for (name, bytes) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

/// Date the files of each folder of `folders` so that a plan takes the folders in that order.
fn plan_in_order(dir: &Path, folders: &[&str]) {
    use std::time::{Duration, SystemTime};

    for (age, folder) in (0..).zip(folders) {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1000 - age);
        for entry in fs::read_dir(dir.join(folder)).unwrap() {
            let file = fs::File::options().write(true).open(entry.unwrap().path());
            file.unwrap().set_modified(at).unwrap();
        }
    }
}

/// Plan `src`, delete the files `gone`, then execute the plan.
fn import_without(ws: &mut Workspace, src: &Path, gone: &[&str]) -> ImportExecutionSummary {
    let config = ImportConfig::default();
    let planned = plan(&scan(&[src.to_path_buf()]).unwrap(), ws.db(), &config).unwrap();
    for name in gone {
        fs::remove_file(src.join(name)).unwrap();
    }
    execute(&planned, ws, &config, noop_event, &CancellationToken::new()).unwrap()
}

/// The asset the source file `path` became, and the one it is reported as a duplicate of.
fn became(summary: &ImportExecutionSummary, path: &Path) -> (Option<Uuid>, Option<Uuid>) {
    let mut lines = summary.outcomes.iter().filter(|(of, _)| of == path);
    let (_, outcome) = lines.next().expect("the file is reported");
    assert!(lines.next().is_none(), "{} once", path.display());
    match outcome {
        ImportOutcome::Imported { asset_id, .. } => (Some(*asset_id), None),
        ImportOutcome::DuplicateSkipped { existing_uuid } => {
            (None, Some(existing_uuid.parse().unwrap()))
        }
        _ => (None, None),
    }
}

/// The file the run imported and the asset it became, then each duplicate and the asset it names.
fn one_import_and_its_copies(summary: &ImportExecutionSummary) -> (PathBuf, Uuid, Vec<PathBuf>) {
    let mut imported = None;
    for (path, outcome) in &summary.outcomes {
        if let ImportOutcome::Imported { asset_id, .. } = outcome {
            assert!(imported.is_none(), "one import: {:?}", summary.outcomes);
            imported = Some((path.clone(), *asset_id));
        }
    }
    let (path, asset) = imported.expect("one file was imported");
    let copies = summary
        .outcomes
        .iter()
        .filter_map(|(copy, outcome)| match outcome {
            ImportOutcome::DuplicateSkipped { existing_uuid } => {
                assert_eq!(*existing_uuid, asset.to_string(), "{}", copy.display());
                Some(copy.clone())
            }
            _ => None,
        })
        .collect();
    (path, asset, copies)
}

/// Pipeline P2: identical files of one run become one asset, and each other copy names it.
#[test]
fn identical_files_of_one_run_become_one_asset() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    write_files(
        src.path(),
        &[
            ("a.jpg", b"one photo"),
            ("backup/a.jpg", b"one photo"),
            ("backup/old/renamed.jpg", b"one photo"),
        ],
    );
    let mut ws = signed_workspace(lib_dir.path());
    let summary = import_all(&mut ws, src.path());
    let (_, asset, copies) = one_import_and_its_copies(&summary);
    assert_eq!(copies.len(), 2);
    assert_eq!(ws.asset_ids(), [asset]);
    assert_eq!(summary.held_sources().len(), 3, "a Move may release all");
}

/// If the copy that was to be imported fails, or is not the same file any more, another is
/// imported in its place, and nothing is reported as held that the library does not have.
#[test]
fn another_copy_is_imported_when_the_first_cannot_be() {
    for first_changed in [false, true] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let files: [(&str, &[u8]); 3] = [("1.jpg", b"it"), ("2.jpg", b"it"), ("3.jpg", b"it")];
        write_files(src.path(), &files);
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig::default();
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();

        let first = planned.actions[0].0.primary_path().clone();
        if first_changed {
            faults::edit_during_read(&first, b"edited during the read");
        } else {
            fs::remove_file(&first).unwrap();
        }
        let token = CancellationToken::new();
        let mut summary = execute(&planned, &mut ws, &config, noop_event, &token).unwrap();

        let (path, outcome) = summary.outcomes.remove(0);
        assert_eq!(path, first);
        assert_eq!(
            matches!(outcome, ImportOutcome::ChangedSincePlan),
            first_changed,
            "{outcome:?}"
        );
        assert_eq!(summary.error_count(), 0, "only the first is refused");
        let (_, asset, copies) = one_import_and_its_copies(&summary);
        assert_eq!(copies.len(), 1, "the third copy names the second's asset");
        assert_eq!(ws.read_plaintext(&asset).unwrap(), b"it");
    }
}

/// Identical files `stale.jpg`, `kept.jpg` and `later.jpg` in `src`, of which the middle one has the
/// date of the photo and the others that of a copying. The newest comes first in a plan.
pub(crate) fn copies_of_one_photo(src: &Path) {
    for (name, modified) in [
        ("stale.jpg", 1_700_000_000),
        ("kept.jpg", 1_551_675_967),
        ("later.jpg", 1_600_000_000),
    ] {
        dated_file(&src.join(name), b"a scan", modified);
    }
}

/// Write `bytes` at `path`, last modified at the second `modified`.
fn dated_file(path: &Path, bytes: &[u8], modified: u64) {
    fs::write(path, bytes).unwrap();
    let at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(modified);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(at).unwrap();
}

/// Assert that the one asset of `ws` is dated by `kept.jpg` of [`copies_of_one_photo`].
pub(crate) fn assert_dated_by_the_earliest_copy(ws: &Workspace) {
    let ids = ws.asset_ids();
    let [id] = ids[..] else {
        panic!("{} assets", ids.len());
    };
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.capture_timestamp, "2019-03-04T05:06:07Z");
    assert_eq!(sidecar.capture_source, Some(CaptureSource::Filesystem));
    let times = sidecar.source_times.as_ref().unwrap();
    assert_eq!(times.modified.as_deref(), Some("2019-03-04T05:06:07Z"));
    let original = ws.original_path(&id).unwrap();
    assert!(original.starts_with(ws.root().join("media/2019/2019-03")));
}

/// Metadata M2: a copy made without its dates has later ones, so of identical files the earliest
/// date is taken, whichever file is imported and however many threads read them. Each is still read
/// once.
#[test]
fn identical_files_are_dated_by_the_earliest_of_them() {
    let src = TempDir::new().unwrap();
    copies_of_one_photo(src.path());
    for threads in [1, 8] {
        let lib = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib.path());
        let config = ImportConfig::default();
        let planned = plan(
            &scan(&[src.path().to_path_buf()]).unwrap(),
            ws.db(),
            &config,
        )
        .unwrap();
        let first = planned.actions[0].0.primary_path();
        assert!(first.ends_with("stale.jpg"), "the newest is imported");
        let read = faults::bytes_read(&src.path().join("kept.jpg"));
        let summary = execute_batched(
            &planned,
            &mut ws,
            &config,
            &SourceMetadataIndex::empty(),
            noop_event,
            &CancellationToken::new(),
            IMPORT_BATCH_SIZE,
            Limits {
                threads,
                ..Limits::default()
            },
            &mut (),
        )
        .unwrap();
        assert_eq!(summary.dated_by(CaptureSource::Filesystem), 1);
        assert_eq!(summary.duplicate_count(), 2);
        assert_dated_by_the_earliest_copy(&ws);
        assert_eq!(faults::bytes_read(&src.path().join("kept.jpg")), read + 6);
    }
}

/// Metadata M2 when the source goes before the copy with the earliest date is read: the photo is left
/// to the next run, because the date that is signed stays.
#[test]
fn a_photo_whose_copies_were_not_all_read_waits_for_the_next_run() {
    let dir = TempDir::new().unwrap();
    let (src, lib) = (dir.path().join("src"), TempDir::new().unwrap());
    fs::create_dir(&src).unwrap();
    copies_of_one_photo(&src);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let planned = plan(&scan(std::slice::from_ref(&src)).unwrap(), ws.db(), &config).unwrap();
    assert!(planned.actions[0].0.primary_path().ends_with("stale.jpg"));
    faults::fail(&src.join("kept.jpg"), faults::Op::Open, 100);
    faults::fail(&src, faults::Op::Stat, 4);
    let summary = run(&planned, &mut ws);
    let gone = ImportStop::SourceGone(SourceGone(src.clone(), Some(src.join("kept.jpg"))));
    assert_eq!(summary.stopped, Some(gone));
    assert_eq!((summary.imported_count(), summary.not_reached), (0, 3));

    let back = dir.path().join("back");
    fs::rename(&src, &back).unwrap();
    assert_eq!(import_all(&mut ws, &back).imported_count(), 1);
    assert_dated_by_the_earliest_copy(&ws);
}

/// A video whose container says when it was taken needs no date of a copy, and keeps its own as what
/// its file was dated.
#[test]
fn a_video_dated_by_its_container_keeps_the_times_of_its_own_file() {
    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let video = capsule_core::media::video::fixtures::mov_recorded(3_729_215_167, None);
    dated_file(&src.path().join("new.mov"), &video, 1_700_000_000);
    dated_file(&src.path().join("old.mov"), &video, 1_551_675_967);
    let mut ws = signed_workspace(lib.path());
    let summary = import_all(&mut ws, src.path());
    assert_eq!(summary.dated_by(CaptureSource::Container), 1);
    let sidecar = &ws.asset(&ws.asset_ids()[0]).unwrap().sidecar;
    assert_eq!(sidecar.original_filename.as_deref(), Some("new.mov"));
    let times = sidecar.source_times.as_ref().unwrap();
    assert_eq!(times.modified.as_deref(), Some("2023-11-14T22:13:20Z"));
}

/// A copy that a later run finds is a duplicate of the photo in the library, whatever its date. The
/// report names it, and the signed date stays as it is.
#[test]
fn a_copy_with_an_earlier_date_in_a_later_run_changes_no_signed_date() {
    let (first, second) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let lib = TempDir::new().unwrap();
    dated_file(&first.path().join("stale.jpg"), b"a scan", 1_700_000_000);
    let mut ws = signed_workspace(lib.path());
    import_all(&mut ws, first.path());
    let id = ws.asset_ids()[0];
    let before = ws.asset(&id).unwrap().sidecar.clone();
    assert_eq!(before.capture_timestamp, "2023-11-14T22:13:20Z");

    let copy = second.path().join("kept.jpg");
    dated_file(&copy, b"a scan", 1_551_675_967);
    let summary = import_all(&mut ws, second.path());
    let [(path, ImportOutcome::DuplicateSkipped { existing_uuid })] = &summary.outcomes[..] else {
        panic!("{:?}", summary.outcomes);
    };
    assert_eq!((path, existing_uuid), (&copy, &id.to_string()));
    assert_eq!(ws.asset(&id).unwrap().sidecar, before);
}

/// Overwrites the first copy that is to be encrypted with other bytes of its length.
struct SpoilsFirstCopy {
    staging: PathBuf,
    spoiled: std::sync::atomic::AtomicBool,
}

impl crate::import::StageObserver for SpoilsFirstCopy {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn stage(&self, event: crate::import::StageEvent) {
        if event.stage == crate::import::ImportStage::Encrypting
            && !self.spoiled.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            for copy in fs::read_dir(&self.staging).unwrap() {
                let copy = copy.unwrap().path();
                let len = fs::read(&copy).unwrap().len();
                fs::write(copy, vec![0; len]).unwrap();
            }
        }
    }
}

/// Spoils the copy of the first file, and the second file itself once that is announced.
struct SpoilsBoth {
    first: SpoilsFirstCopy,
    second: std::path::PathBuf,
    stages: std::sync::Mutex<Vec<crate::import::StageEvent>>,
}

impl crate::import::StageObserver for SpoilsBoth {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn stage(&self, event: crate::import::StageEvent) {
        self.first.stage(event);
        let mut stages = self.stages.lock().unwrap();
        if stages
            .last()
            .is_some_and(|last| last.asset_id != event.asset_id)
        {
            fs::write(&self.second, vec![8; 100_000]).unwrap();
        }
        stages.push(event);
    }
}

/// A file that has to be read in its turn is announced before that, and one that then cannot be taken
/// ends as failed.
#[test]
fn a_file_read_in_its_turn_is_announced_first() {
    use crate::import::ImportStage::{Failed, Processing, Queued};

    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let photo = vec![7; 100_000];
    write_files(src.path(), &[("1/a.jpg", &photo), ("2/a.jpg", &photo)]);
    plan_in_order(src.path(), &["1", "2"]);
    let mut ws = signed_workspace(lib.path());
    let observer = std::sync::Arc::new(SpoilsBoth {
        first: SpoilsFirstCopy {
            staging: lib.path().join(".library/staging"),
            spoiled: false.into(),
        },
        second: src.path().join("2/a.jpg"),
        stages: std::sync::Mutex::default(),
    });
    ws.observe_import(Some(observer.clone()));

    let summary = import_all(&mut ws, src.path());

    assert_eq!(summary.imported_count(), 0, "{:?}", summary.outcomes);
    let stages = observer.stages.lock().unwrap();
    let second = stages.last().unwrap().asset_id;
    let of_second = stages.iter().filter(|event| event.asset_id == second);
    let of_second: Vec<_> = of_second.map(|event| event.stage).collect();
    assert_eq!(of_second, [Queued, Processing, Failed]);
    assert_ne!(stages[0].asset_id, second);
}

/// A staged copy that is not what was read is not signed. The second file of the export with the same
/// bytes was only hashed, so it is read again to stand in (pipeline R1), and is refused if it has
/// other bytes by then (E10).
#[test]
fn a_spoiled_copy_is_refused_and_a_file_read_again_must_be_the_same() {
    for edited in [false, true] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let photo = vec![7; 100_000];
        write_files(src.path(), &[("1/a.jpg", &photo), ("2/a.jpg", &photo)]);
        plan_in_order(src.path(), &["1", "2"]);
        let second = src.path().join("2/a.jpg");
        let records = [(second.clone(), ExtractedMetadata::default())];
        let index = SourceMetadataIndex::from_records(records.into());
        let mut ws = signed_workspace(lib_dir.path());
        ws.observe_import(Some(std::sync::Arc::new(SpoilsFirstCopy {
            staging: lib_dir.path().join(".library/staging"),
            spoiled: false.into(),
        })));
        let config = ImportConfig::default();
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        let edit_after_the_first = |event| {
            if edited
                && matches!(
                    event,
                    ImportProgressEvent::CandidateCompleted { index: 0, .. }
                )
            {
                fs::write(&second, vec![8; 100_000]).unwrap();
            }
        };
        let token = CancellationToken::new();
        let summary = execute_with_source_metadata(
            &planned,
            &mut ws,
            &config,
            &index,
            edit_after_the_first,
            &token,
        )
        .unwrap();

        let (first, refused) = &summary.outcomes[0];
        assert_eq!(*first, src.path().join("1/a.jpg"));
        assert!(
            matches!(refused, ImportOutcome::CorruptUnreadable(_)),
            "{refused:?}"
        );
        let (path, outcome) = &summary.outcomes[1];
        assert_eq!(*path, second);
        assert_eq!(faults::bytes_read(&second), 200_000, "read again");
        if edited {
            assert!(
                matches!(outcome, ImportOutcome::ChangedSincePlan),
                "{outcome:?}"
            );
            assert!(ws.asset_ids().is_empty());
        } else {
            let asset = became(&summary, &second).0.expect("it stands in");
            assert_eq!(ws.read_plaintext(&asset).unwrap(), photo);
        }
        let staging = lib_dir.path().join(".library/staging");
        assert_eq!(fs::read_dir(staging).unwrap().count(), 0);
    }
}

/// Three photos in the folder `share` of a new directory, planned in the order of their names: they
/// are of one time, the first two are the smaller, and the path settles those.
fn planned_share(ws: &Workspace) -> (TempDir, Vec<PathBuf>, ImportActionPlan) {
    let dir = TempDir::new().unwrap();
    let share = dir.path().join("share");
    write_files(
        &share,
        &[("1.jpg", b"one"), ("2.jpg", b"pair"), ("3.jpg", b"three")],
    );
    let at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
    let paths: Vec<PathBuf> = ["1.jpg", "2.jpg", "3.jpg"]
        .iter()
        .map(|name| share.join(name))
        .collect();
    for path in &paths {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }
    let scanned = scan(&[share]).unwrap();
    let planned = plan(&scanned, ws.db(), &ImportConfig::default()).unwrap();
    (dir, paths, planned)
}

fn run(planned: &ImportActionPlan, ws: &mut Workspace) -> ImportExecutionSummary {
    let token = CancellationToken::new();
    execute(planned, ws, &ImportConfig::default(), noop_event, &token).unwrap()
}

/// A file that is edited while it is read is not imported as parts of two versions. The next run
/// takes it as it is then. One that was edited between the plan and its read is imported as it is.
#[test]
fn a_file_that_changes_during_its_read_is_reported_and_the_next_run_takes_it() {
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let (dir, paths, planned) = planned_share(&ws);
    fs::write(&paths[0], b"one, edited since the plan").unwrap();
    faults::edit_during_read(&paths[1], b"TWO, edited");
    let summary = run(&planned, &mut ws);
    assert_eq!((summary.imported_count(), summary.error_count()), (2, 1));
    let changed = summary.outcomes.iter().find(|(path, _)| *path == paths[1]);
    assert!(
        matches!(changed, Some((_, ImportOutcome::ChangedSincePlan))),
        "{changed:?}"
    );
    assert_eq!(summary.stopped, None);

    let summary = import_all(&mut ws, &dir.path().join("share"));
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (1, 2)
    );
}

/// Pipeline S10, in the import itself: a failure that passes costs nothing, and one that does not
/// costs the one file.
#[test]
fn a_read_that_fails_during_the_import_is_tried_again_and_then_reported() {
    use crate::import::steady::faults::{Op, fail};

    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let (_dir, paths, planned) = planned_share(&ws);
    fail(&paths[0], Op::Read, 3);
    fail(&paths[1], Op::Read, 100);
    let summary = run(&planned, &mut ws);
    assert_eq!((summary.imported_count(), summary.error_count()), (2, 1));
    let (_, failed) = summary
        .outcomes
        .iter()
        .find(|(path, _)| *path == paths[1])
        .unwrap();
    assert!(
        matches!(failed, ImportOutcome::CorruptUnreadable(_)),
        "{failed:?}"
    );
    assert_eq!(
        summary.stopped, None,
        "the source is there, the file is not"
    );
}

/// Pipeline S11: a source that goes away in the middle of the run ends it. What came before is
/// kept, the library opens clean, and the next run goes on.
#[test]
fn a_source_that_disappears_stops_the_run_and_the_next_goes_on() {
    use crate::import::record::{ImportRecords, RunState};
    use crate::import::steady::faults::{Op, fail};

    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let (dir, paths, planned) = planned_share(&ws);
    let share = dir.path().join("share");
    // The first file is read, then the connection is lost for good.
    fail(&paths[1], Op::Open, 100);
    fail(&share, Op::Stat, 4);
    let summary = run(&planned, &mut ws);
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 1));
    assert_eq!(
        summary.stopped,
        Some(ImportStop::SourceGone(SourceGone(
            share.clone(),
            Some(paths[1].clone())
        )))
    );
    assert_eq!(summary.not_reached, 1);
    let records = ImportRecords::of(lib_dir.path());
    let last = records.run_ids().unwrap().pop().unwrap();
    assert_eq!(records.run(last).unwrap().state, RunState::Stopped);

    // The folder itself is taken away, and brought back under a name with no faults.
    let away = dir.path().join("away");
    fs::rename(&share, &away).unwrap();
    let summary = run(&planned, &mut ws);
    assert_eq!(summary.imported_count(), 0);
    assert_eq!((summary.error_count(), summary.not_reached), (1, 2));
    drop(ws);

    let kdf = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::open(lib_dir.path(), b"passphrase", kdf).unwrap();
    assert!(ws.unanchored_sidecars().is_empty(), "it opens clean");
    let summary = import_all(&mut ws, &away);
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (2, 1)
    );
}

/// Eight photos of different sizes, and the plan to import them in `mode`.
fn planned_photos(src: &Path, ws: &Workspace, mode: ImportMode) -> ImportActionPlan {
    let names: Vec<String> = (0..8).map(|n| format!("{n}.jpg")).collect();
    for (n, name) in names.iter().enumerate() {
        write_files(src, &[(name, &vec![b'x'; 100 + n])]);
    }
    let config = in_mode(mode);
    plan(&scan(&[src.to_path_buf()]).unwrap(), ws.db(), &config).unwrap()
}

fn in_mode(import_mode: ImportMode) -> ImportConfig {
    ImportConfig {
        import_mode,
        ..ImportConfig::default()
    }
}

fn run_in(
    mode: ImportMode,
    planned: &ImportActionPlan,
    ws: &mut Workspace,
) -> Result<ImportExecutionSummary, ExecError> {
    let token = CancellationToken::new();
    execute(planned, ws, &in_mode(mode), noop_event, &token)
}

/// A run that has only a damaged file left to read does not call the disk dead when files were there
/// unchanged. Without any sign of the disk it says that nothing could be read.
#[test]
fn a_damaged_file_beside_unchanged_ones_is_no_dead_disk() {
    use crate::import::record::ImportRecords;

    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    write_files(&src.path().join("bad"), &[("bad.jpg", b"damaged")]);
    let bad = src.path().join("bad/bad.jpg");
    faults::break_disk(&bad);
    let alone = import_all(&mut ws, &src.path().join("bad"));
    assert_eq!((alone.error_count(), alone.nothing_read), (1, true));

    dated_file(&src.path().join("1.jpg"), b"one", 2000);
    dated_file(&src.path().join("2.jpg"), b"second", 2000);
    let first = import_all(&mut ws, src.path());
    assert_eq!((first.imported_count(), first.nothing_read), (2, false));
    let config = ImportConfig {
        known: ImportRecords::of(lib_dir.path()).known_sources().unwrap(),
        ..ImportConfig::default()
    };
    let read = faults::bytes_read(&src.path().join("1.jpg"));
    let planned = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let token = CancellationToken::new();
    let again = execute(&planned, &mut ws, &config, noop_event, &token).unwrap();
    assert_eq!(faults::bytes_read(&src.path().join("1.jpg")), read);
    assert_eq!((again.error_count(), again.nothing_read), (1, false));
}

/// Pipeline S11 for a run that relocates: what reads is moved away, so only the library on the same
/// disk can tell that the disk died.
#[cfg(unix)]
#[test]
fn a_relocation_ends_when_the_disk_dies_after_its_files_moved() {
    use crate::library::LibraryGone;
    use crate::library::volume::faults::{BROKEN, fail};

    let dir = TempDir::new().unwrap();
    let (src, lib) = (dir.path().join("src"), dir.path().join("lib"));
    let mut ws = signed_workspace(&lib);
    fs::create_dir_all(src.join("bad")).unwrap();
    for n in 0..8_usize {
        // The newest are taken first.
        dated_file(&src.join(format!("{n}.jpg")), &vec![b'x'; 100 + n], 2000);
    }
    for n in 0..40_usize {
        let path = src.join(format!("bad/{n}.jpg"));
        dated_file(&path, &vec![b'y'; 500 + n], 1000);
    }
    let config = in_mode(ImportMode::Relocate);
    let planned = plan(&scan(std::slice::from_ref(&src)).unwrap(), ws.db(), &config).unwrap();
    faults::break_disk(&src.join("bad"));
    let dies = |event| {
        if matches!(
            event,
            ImportProgressEvent::CandidateStarted { index: 8, .. }
        ) {
            fail(&lib, BROKEN, 0);
        }
    };
    let token = CancellationToken::new();
    let summary = execute(&planned, &mut ws, &config, dies, &token).unwrap();
    let gone = ImportStop::LibraryGone(LibraryGone(lib));
    assert_eq!(summary.stopped, Some(gone));
    let counts = (summary.imported_count(), summary.error_count());
    assert_eq!((counts, summary.not_reached), ((8, 1), 39));
}

/// Pipeline S11 and M4: a TIFF is read once more for its EXIF, where it is if the run relocates. A
/// source that goes away then stops the run like one that goes away before, and the file stays.
#[cfg(unix)]
#[test]
fn a_source_that_goes_away_before_the_exif_of_a_tiff_stops_the_run() {
    let dir = TempDir::new().unwrap();
    let (src, lib) = (dir.path().join("src"), dir.path().join("lib"));
    let mut ws = signed_workspace(&lib);
    fs::create_dir_all(&src).unwrap();
    let mut tiff = b"II\x2A\0\x08\0\0\0".to_vec();
    tiff.resize(1000, 0);
    let path = src.join("a.tiff");
    // The newest is taken first.
    dated_file(&path, &tiff, 2000);
    dated_file(&src.join("b.jpg"), b"later", 1000);
    let config = in_mode(ImportMode::Relocate);
    let planned = plan(&scan(std::slice::from_ref(&src)).unwrap(), ws.db(), &config).unwrap();
    faults::lose(&src, &path, faults::Op::Open, 1);
    let token = CancellationToken::new();
    let summary = execute(&planned, &mut ws, &config, noop_event, &token).unwrap();
    // The 14 bytes are its directory, which says whether it is damaged.
    assert_eq!(
        faults::bytes_read(&path),
        1000 + 14,
        "it was read whole before"
    );
    let gone = SourceGone(src, Some(path.clone()));
    assert_eq!(summary.stopped, Some(ImportStop::SourceGone(gone)));
    assert_eq!((summary.error_count(), summary.not_reached), (1, 1));
    assert_eq!(fs::read(&path).unwrap(), tiff);
}

/// Pipeline S11: the disk of the source dies while the system still lists it from memory. The run
/// stops at the first file and does not wait for each of the others.
#[test]
fn a_source_whose_disk_dies_stops_the_run() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let planned = planned_photos(src.path(), &ws, ImportMode::Copy);
    // Some were read before, as the scan and the plan read some.
    for name in ["6.jpg", "7.jpg"] {
        let mut file = SourceFile::open(&src.path().join(name)).unwrap();
        io::copy(&mut file, &mut io::sink()).unwrap();
    }
    faults::break_disk(src.path());
    let summary = run(&planned, &mut ws);
    let first = planned.actions[0].0.primary_path().clone();
    let gone = SourceGone(src.path().to_path_buf(), Some(first));
    assert_eq!(summary.stopped, Some(ImportStop::SourceGone(gone)));
    assert_eq!((summary.error_count(), summary.not_reached), (1, 7));
}

/// Pipeline S11: a disk that answers is not gone, however many of its files are damaged. The run goes
/// to its end and names each, also when it relocates and only the damaged ones are left behind.
#[cfg(unix)]
#[test]
fn a_source_with_many_damaged_files_is_imported_to_its_end() {
    for mode in [ImportMode::Copy, ImportMode::Relocate] {
        let dir = TempDir::new().unwrap();
        let (src, lib) = (dir.path().join("src"), dir.path().join("lib"));
        let mut ws = signed_workspace(&lib);
        let bad = src.join("bad");
        for n in 0..40_usize {
            write_files(&bad, &[(&format!("{n}.jpg"), &vec![b'y'; 500 + n])]);
        }
        let config = in_mode(mode);
        planned_photos(&src, &ws, mode);
        let planned = plan(&scan(std::slice::from_ref(&src)).unwrap(), ws.db(), &config).unwrap();
        faults::break_disk(&bad);
        let summary = run_in(mode, &planned, &mut ws).unwrap();
        assert_eq!(summary.stopped, None, "{mode:?}");
        let counts = (summary.imported_count(), summary.error_count());
        assert_eq!(counts, (8, 40), "{mode:?}");
        assert!(!summary.nothing_read, "{mode:?}");

        // Again, when nothing but them is new.
        let planned = plan(&scan(&[src]).unwrap(), ws.db(), &config).unwrap();
        let summary = run_in(mode, &planned, &mut ws).unwrap();
        assert_eq!(
            (
                summary.stopped.clone(),
                summary.error_count(),
                summary.nothing_read
            ),
            (None, 40, false),
            "{mode:?}"
        );
    }
}

/// Pipeline P8: the index does not take a batch because the volume is full. The run ends with its
/// report, which has what was imported, and the next import or open has it all.
#[test]
fn a_batch_that_finds_no_room_ends_the_run_with_its_report() {
    use crate::library::volume::faults::{FULL, fail};

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let planned = planned_photos(src.path(), &ws, ImportMode::Copy);
    // The commit is what fails.
    let db = ws.db().connection();
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE owner (id INTEGER PRIMARY KEY);
         CREATE TABLE owned (id INTEGER REFERENCES owner DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER orphan AFTER INSERT ON assets BEGIN INSERT INTO owned VALUES (1); END;",
    )
    .unwrap();
    let done = std::cell::Cell::new(0);
    let on_event = |event| {
        if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
            done.set(done.get() + 1);
            if done.get() == 8 {
                fail(lib_dir.path(), FULL, 0);
            }
        }
    };
    let token = CancellationToken::new();
    let config = ImportConfig::default();
    let summary = execute(&planned, &mut ws, &config, on_event, &token).unwrap();
    assert!(
        matches!(summary.stopped, Some(ImportStop::NoSpace(_))),
        "{summary:?}"
    );
    assert_eq!((summary.imported_count(), summary.not_reached), (8, 0));

    // The rows went with the batch, and the next import does not take the photos for new ones.
    fail(lib_dir.path(), FULL, u32::MAX);
    let mend = "DROP TRIGGER orphan; DROP TABLE owned; DROP TABLE owner;";
    ws.db().connection().execute_batch(mend).unwrap();
    assert!(ws.db().asset_ids().unwrap().is_empty());
    let summary = execute(&planned, &mut ws, &config, |_| {}, &token).unwrap();
    let counts = (summary.imported_count(), summary.duplicate_count());
    assert_eq!((counts, ws.asset_ids().len()), ((0, 8), 8), "{summary:?}");
}

/// Pipeline P8 and S11: a volume of the library that fills up or fails at any write stops the run
/// and says so, in one way, whichever write it was. Nothing is reported as a broken file, and the
/// next run finishes.
#[cfg(unix)]
#[test]
fn a_library_that_takes_no_writes_stops_the_run_at_any_write() {
    use crate::library::volume::faults::{BROKEN, FULL, fail};

    for mode in [ImportMode::Copy, ImportMode::Relocate] {
        for code in [FULL, BROKEN] {
            for passes in [0, 1, 2, 5, 13] {
                let case = format!("{mode:?} {code} after {passes}");
                let dir = TempDir::new().unwrap();
                let (src, lib) = (dir.path().join("src"), dir.path().join("lib"));
                let mut ws = signed_workspace(&lib);
                let planned = planned_photos(&src, &ws, mode);
                fail(&lib, code, passes);
                let summary = run_in(mode, &planned, &mut ws).expect(&case);
                assert_eq!(summary.error_count(), 0, "{case}: {summary:?}");
                let done = summary.imported_count() + summary.not_reached;
                assert_eq!(done, 8, "{case}");
                match summary.stopped.expect(&case) {
                    ImportStop::NoSpace(space) if code == FULL => {
                        // The disk of this test has room, and refuses all the same.
                        assert!(space.no_more_files, "{case}");
                        let said = space.to_string();
                        assert!(
                            said.contains("inodes") && !said.contains("at least"),
                            "{said}"
                        );
                    }
                    ImportStop::LibraryGone(gone) if code == BROKEN => {
                        assert_eq!(gone, LibraryGone(lib.clone()), "{case}");
                    }
                    other => panic!("{case}: {other:?}"),
                }

                fail(&lib, code, u32::MAX);
                drop(ws);
                let kdf = Argon2Params {
                    mem_kib: 64,
                    t_cost: 1,
                    p_cost: 1,
                };
                let mut ws = Workspace::open(&lib, b"passphrase", kdf).unwrap();
                let config = in_mode(mode);
                let planned = plan(&scan(&[src]).unwrap(), ws.db(), &config).unwrap();
                let summary = run_in(mode, &planned, &mut ws).unwrap();
                assert_eq!((summary.stopped, ws.asset_ids().len()), (None, 8), "{case}");
            }
        }
    }
}

/// The catalog also says that a disk is full when it is that of its temporary files. The library is
/// not blamed for it while its own volume has room.
#[test]
fn a_full_disk_that_is_not_the_librarys_is_named_as_such() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let planned = planned_photos(src.path(), &ws, ImportMode::Copy);
    let db = ws.db().connection();
    // A few rows would fit in the pages there are, so each brings more than fits.
    db.execute_batch(
        "CREATE TABLE filler (bytes BLOB);
         CREATE TRIGGER fill AFTER INSERT ON assets
         BEGIN INSERT INTO filler VALUES (zeroblob(1000000)); END;
         PRAGMA max_page_count = 1",
    )
    .unwrap();
    let told = match run_in(ImportMode::Copy, &planned, &mut ws) {
        Ok(summary) => {
            assert_eq!(summary.stopped, None);
            format!("{:?}", summary.outcomes)
        }
        Err(error) => error.to_string(),
    };
    assert!(
        told.contains("a disk is full, and not that of the library"),
        "{told}"
    );
}

/// The time left goes by bytes: those of each candidate add up to what the start announced, for
/// files that are imported and for duplicates alike.
#[test]
fn progress_counts_the_bytes_of_every_file() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    write_files(
        src.path(),
        &[("a.jpg", b"one"), ("b.jpg", b"three"), ("copy.jpg", b"one")],
    );
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig::default();
    for imported in [2, 0] {
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        let (announced, told) = (std::cell::Cell::new(0), std::cell::RefCell::new(Vec::new()));
        let on_event = |event| match event {
            ImportProgressEvent::ImportStarted { total_bytes, .. } => announced.set(total_bytes),
            ImportProgressEvent::CandidateCompleted { bytes, .. } => told.borrow_mut().push(bytes),
            _ => {}
        };
        let token = CancellationToken::new();
        let summary = execute(&planned, &mut ws, &config, on_event, &token).unwrap();
        assert_eq!(summary.imported_count(), imported);
        let told = told.into_inner();
        assert_eq!((announced.get(), told.len()), (11, 3));
        assert_eq!(told.iter().sum::<u64>(), 11);
    }
}

/// The file in hand is finished, nothing after it is begun, and a new run takes the rest.
#[test]
fn a_cancelled_run_finishes_its_file_and_the_next_goes_on() {
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let (dir, _, planned) = planned_share(&ws);
    let token = CancellationToken::new();
    let cancel_in_the_first = |event: ImportProgressEvent| {
        if matches!(event, ImportProgressEvent::CandidateStarted { .. }) {
            token.cancel();
        }
    };
    let config = ImportConfig::default();
    let summary = execute(&planned, &mut ws, &config, cancel_in_the_first, &token).unwrap();
    assert_eq!(summary.outcomes.len(), 1);
    assert_eq!(summary.imported_count(), 1);
    assert_eq!(summary.stopped, Some(ImportStop::Cancelled));
    assert_eq!(summary.not_reached, 2);

    let summary = import_all(&mut ws, &dir.path().join("share"));
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (2, 1)
    );
}

/// A plan that does not fit is refused before its first file, and before the run has a record.
#[test]
fn a_plan_that_does_not_fit_is_refused_before_the_first_file() {
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let (_dir, paths, mut planned) = planned_share(&ws);
    let huge = planned.seen.get_mut(&paths[0]).unwrap();
    huge.stat.as_mut().unwrap().len = u64::MAX / 2;
    let token = CancellationToken::new();
    let config = ImportConfig::default();
    let refused = execute(&planned, &mut ws, &config, |_| panic!("begun"), &token).unwrap_err();
    let space: &NotEnoughSpace = refused.downcast_ref().unwrap();
    assert_eq!(space.needed, u64::MAX / 2 + PREVIEW_ESTIMATE + 9);
    assert_eq!(faults::bytes_read(&paths[1]), 0, "nothing was read");
    assert!(ws.asset_ids().is_empty());
    let records = crate::import::record::ImportRecords::of(lib_dir.path());
    assert!(records.run_ids().unwrap().is_empty());
}

/// Files that may all be copies are not refused up front. The run stops at the first that has no
/// room, keeps what came before, and the next goes on. A duplicate needs no room.
#[test]
fn a_run_stops_at_the_file_that_has_no_room_and_the_next_goes_on() {
    use crate::library::space::room;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    for (name, byte) in [("1.bin", 1), ("2.bin", 1), ("3.bin", 2), ("4.bin", 3)] {
        fs::write(src.path().join(name), [byte; 100]).unwrap();
    }
    plan_in_order(src.path(), &["."]);
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig::default();
    let planned = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    room::say(lib_dir.path(), 100);
    let full_after_the_first = |event| {
        if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
            room::say(lib_dir.path(), 99);
        }
    };
    let summary = execute_batched(
        &planned,
        &mut ws,
        &config,
        &SourceMetadataIndex::empty(),
        full_after_the_first,
        &CancellationToken::new(),
        IMPORT_BATCH_SIZE,
        Limits {
            threads: 1,
            memory: 0,
            staging: 0,
        },
        &mut (),
    )
    .unwrap();
    let space = NotEnoughSpace {
        needed: 100,
        available: 99,
        no_more_files: false,
    };
    assert_eq!(summary.stopped, Some(ImportStop::NoSpace(space)));
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (1, 1)
    );
    assert_eq!((summary.error_count(), summary.not_reached), (0, 2));

    room::say(lib_dir.path(), 1 << 30);
    let summary = import_all(&mut ws, src.path());
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (2, 2)
    );
}

/// The pictures of `asset`: whether it has a thumbnail, and whether it has a preview.
fn pictures(ws: &Workspace, asset: Uuid) -> (bool, bool) {
    use capsule_core::crypto::provenance::DerivativeRole;

    let has = |role| ws.stored_derivative(&asset, role).unwrap().is_some();
    (has(DerivativeRole::Thumbnail), has(DerivativeRole::Preview))
}

/// Import `src` into `ws` as `config` says, with `on_event` called for what happens.
fn import_with(
    ws: &mut Workspace,
    src: &Path,
    config: &ImportConfig,
    on_event: impl Fn(ImportProgressEvent),
) -> ImportExecutionSummary {
    let planned = plan(&scan(&[src.to_path_buf()]).unwrap(), ws.db(), config).unwrap();
    execute(&planned, ws, config, on_event, &CancellationToken::new()).unwrap()
}

/// Thumbnails M6: an import makes the preview of a photo larger than one. A run told to leave the
/// previews makes none and says so, and they are made later.
#[test]
fn an_import_makes_the_previews_unless_told_to_leave_them() {
    use crate::lifecycle::derivative_fixtures::jpeg;

    let src = TempDir::new().unwrap();
    fs::write(src.path().join("large.jpg"), jpeg(3200, 40, None)).unwrap();
    for (previews, to_make, has_preview) in [(Previews::Now, 0, true), (Previews::Later, 1, false)]
    {
        let lib_dir = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig {
            previews,
            ..ImportConfig::default()
        };
        let summary = import_with(&mut ws, src.path(), &config, noop_event);
        assert_eq!(summary.imported_count(), 1);
        assert_eq!(summary.previews_to_make(), to_make);
        let asset = ws.asset_ids()[0];
        assert_eq!(pictures(&ws, asset), (true, has_preview));

        let made = ws.make_missing_derivatives(&CancellationToken::new(), |_| ());
        assert_eq!(made.unwrap().previews, to_make);
        assert_eq!(pictures(&ws, asset), (true, true));
    }
    assert_eq!(ImportConfig::default().previews, Previews::Now);
}

/// Previews count in the room a plan is refused for, as far as their size can be foreseen. A file
/// that has none adds nothing, and neither does a run that leaves them.
#[test]
fn the_likely_size_of_the_previews_is_asked_for() {
    let len_of = |name: &str, len: u64, previews| {
        let config = ImportConfig {
            previews,
            ..ImportConfig::default()
        };
        preview_estimate(Path::new(name), len, &config)
    };
    assert_eq!(len_of("a.ARW", 25 << 20, Previews::Now), PREVIEW_ESTIMATE);
    assert_eq!(len_of("a.jpg", 800_000, Previews::Now), 100_000);
    for other in ["a.mov", "a.heic", "a.xmp", "a"] {
        assert_eq!(len_of(other, 25 << 20, Previews::Now), 0, "{other}");
    }
    assert_eq!(len_of("a.ARW", 25 << 20, Previews::Later), 0);
}

/// A run that has no room for the previews of the next group stops before it, so that no photo is
/// stored without its pictures for want of room. Without previews it goes on.
#[test]
fn a_run_stops_before_a_group_whose_previews_have_no_room() {
    use crate::library::space::room;
    use crate::lifecycle::derivative_fixtures::jpeg;

    let src = TempDir::new().unwrap();
    for (n, height) in [(1, 40), (2, 41)] {
        let photo = jpeg(3200, height, None);
        fs::write(src.path().join(format!("{n}.jpg")), photo).unwrap();
    }
    for (previews, imported) in [(Previews::Now, 1), (Previews::Later, 2)] {
        let lib_dir = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig {
            previews,
            ..ImportConfig::default()
        };
        let full_after_the_first = |event| {
            if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
                room::say(lib_dir.path(), 100);
            }
        };
        let summary = import_with(&mut ws, src.path(), &config, full_after_the_first);
        assert_eq!(summary.imported_count(), imported, "{previews:?}");
        let ran_out = matches!(summary.stopped, Some(ImportStop::NoSpace(_)));
        assert_eq!(
            (ran_out, summary.not_reached),
            (imported == 1, 2 - imported)
        );
        assert_eq!(ws.asset_ids().len(), imported);

        room::say(lib_dir.path(), 1 << 30);
        let summary = import_with(&mut ws, src.path(), &config, noop_event);
        assert_eq!(summary.imported_count(), 2 - imported);
        for asset in ws.asset_ids() {
            assert_eq!(pictures(&ws, asset), (true, previews == Previews::Now));
        }
    }
}

/// Pictures that cannot be written cost the photo nothing, and are made later.
#[test]
fn a_photo_whose_pictures_cannot_be_written_is_imported() {
    use crate::lifecycle::derivative_fixtures::jpeg;

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    fs::write(src.path().join("a.jpg"), jpeg(3200, 40, None)).unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    // The folder the pictures go into is found by importing a first photo of the same date.
    let first = import_with(&mut ws, src.path(), &ImportConfig::default(), noop_event);
    assert_eq!(first.imported_count(), 1);
    let mut folders = vec![lib_dir.path().to_path_buf()];
    let pictures_dir = loop {
        let folder = folders.pop().expect("the pictures are in the library");
        let inside: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        if inside
            .iter()
            .any(|path| path.to_string_lossy().ends_with(".thumbnail.jpg"))
        {
            break folder;
        }
        folders.extend(inside.into_iter().filter(|path| path.is_dir()));
    };
    fs::remove_dir_all(&pictures_dir).unwrap();
    fs::write(&pictures_dir, b"in the way").unwrap();

    fs::remove_file(src.path().join("a.jpg")).unwrap();
    fs::write(src.path().join("b.jpg"), jpeg(3200, 41, None)).unwrap();
    let summary = import_with(&mut ws, src.path(), &ImportConfig::default(), noop_event);
    assert_eq!((summary.imported_count(), summary.error_count()), (1, 0));
    assert_eq!(summary.stopped, None);
    assert_eq!(summary.pictures_not_written(), 1);
    assert_eq!(summary.previews_to_make(), 1);
    let ImportOutcome::Imported {
        asset_id,
        pictures_not_written: Some(reason),
        ..
    } = &summary.outcomes[0].1
    else {
        panic!("it is imported, and what is missing is said");
    };
    assert!(
        reason.contains(&*pictures_dir.to_string_lossy()),
        "{reason}"
    );
    assert_eq!(ws.verify(asset_id).unwrap(), VerifyOutcome::Accept);

    fs::remove_file(&pictures_dir).unwrap();
    ws.make_missing_derivatives(&CancellationToken::new(), |_| ())
        .unwrap();
    assert_eq!(pictures(&ws, *asset_id), (true, true));
}

/// How many photos the library shows, and how many assets it has.
fn shown_and_held(ws: &Workspace) -> (usize, usize) {
    let shown = ws.db().query_timeline(0, 100).unwrap().len();
    (shown, ws.asset_ids().len())
}

/// Pipeline P3 within one run: wherever the other copies of a RAW and its JPEG are, and whichever
/// is planned first, the run makes one stack of the two.
#[test]
fn a_pair_and_its_copies_become_one_stack() {
    let (jpeg, raw): (&[u8], &[u8]) = (b"the jpeg", b"the raw");
    let layouts: [&[(&str, &[u8])]; 3] = [
        // A copy of the whole folder.
        &[
            ("x/a.jpg", jpeg),
            ("x/a.arw", raw),
            ("y/a.jpg", jpeg),
            ("y/a.arw", raw),
        ],
        // One of the two, then the pair.
        &[("x/other.jpg", jpeg), ("y/a.jpg", jpeg), ("y/a.arw", raw)],
        // Each of the two apart, then the pair, of which nothing is left to import.
        &[
            ("x/one.jpg", jpeg),
            ("x/two.arw", raw),
            ("y/a.jpg", jpeg),
            ("y/a.arw", raw),
        ],
    ];
    for files in layouts {
        for x_first in [true, false] {
            let src = TempDir::new().unwrap();
            let lib_dir = TempDir::new().unwrap();
            write_files(src.path(), files);
            plan_in_order(src.path(), if x_first { &["x", "y"] } else { &["y", "x"] });
            let mut ws = signed_workspace(lib_dir.path());
            let summary = import_all(&mut ws, src.path());
            assert_eq!(summary.imported_count(), 2, "{files:?}");
            assert_eq!(summary.duplicate_count(), files.len() - 2);
            assert_eq!(shown_and_held(&ws), (1, 2), "{files:?}, x first: {x_first}");
            let shown = &ws.db().query_timeline(0, 10).unwrap()[0];
            let jpeg = capsule_core::crypto::hash::hash_bytes(jpeg).to_hex();
            assert_eq!(shown.hash_sha256, jpeg, "the JPEG stands for the pair");
        }
    }
}

/// Both copies of a Live Photo pair, and the second is a duplicate of the first (issue #1906).
#[test]
fn a_live_photo_and_its_copy_become_one_stack() {
    let id = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
    for (still, ext) in [(iphone_heic(id), "HEIC"), (iphone_jpeg(id), "JPG")] {
        let [x, y] = ["x", "y"].map(|folder| format!("{folder}/IMG_1.{ext}"));
        let clip = iphone_mov(id);
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        write_files(
            src.path(),
            &[
                (&x, &still),
                ("x/IMG_1.MOV", &clip),
                (&y, &still),
                ("y/IMG_1.MOV", &clip),
            ],
        );
        let mut ws = signed_workspace(lib_dir.path());
        let summary = import_all(&mut ws, src.path());
        assert_eq!(summary.imported_count(), 2);
        assert_eq!(summary.duplicate_count(), 2);
        assert_eq!(shown_and_held(&ws), (1, 2));
        let shown = &ws.db().query_timeline(0, 10).unwrap()[0];
        let still = capsule_core::crypto::hash::hash_bytes(&still).to_hex();
        assert_eq!(shown.hash_sha256, still, "the still stands for the pair");
    }
}

/// Two copies of one file in one stack are one asset too.
#[test]
fn a_copy_within_a_stack_is_one_member() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    write_files(
        src.path(),
        &[("a.jpg", b"jpeg"), ("a.jpeg", b"jpeg"), ("a.arw", b"raw")],
    );
    let mut ws = signed_workspace(lib_dir.path());
    let summary = import_all(&mut ws, src.path());
    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (2, 1)
    );
    assert_eq!(shown_and_held(&ws), (1, 2));
}

/// Two photos with equal sidecars, or with JPEGs that a failed copy left empty, stay two photos:
/// neither ends up behind the other, whether they come in one run or in two.
#[test]
fn equal_sidecars_or_empty_files_never_stack_two_photos() {
    for shared in ["xmp", "jpg"] {
        let files = |name: &str| {
            let other = if shared == "xmp" { "jpg" } else { "xmp" };
            let bytes: &[u8] = if shared == "xmp" { b"<preset/>" } else { b"" };
            [
                (
                    format!("{name}/{name}.arw"),
                    format!("raw {name}").into_bytes(),
                ),
                (
                    format!("{name}/{name}.{other}"),
                    format!("own {name}").into_bytes(),
                ),
                (format!("{name}/{name}.{shared}"), bytes.to_vec()),
            ]
        };
        for one_run in [true, false] {
            let src = TempDir::new().unwrap();
            let lib_dir = TempDir::new().unwrap();
            let mut ws = signed_workspace(lib_dir.path());
            for name in ["p", "q"] {
                for (path, bytes) in files(name) {
                    write_files(src.path(), &[(&path, &bytes)]);
                }
                if !one_run {
                    import_all(&mut ws, src.path());
                }
            }
            let summary = import_all(&mut ws, src.path());
            // Each photo gets its own sidecar, whichever run it comes in. An empty JPEG stays.
            let held = if shared == "xmp" { 6 } else { 4 };
            assert_eq!(summary.empty_count(), if shared == "xmp" { 0 } else { 2 });
            assert_eq!(
                shown_and_held(&ws),
                (2, held),
                "{shared}, one run: {one_run}"
            );
            assert_eq!(summary.error_count(), 0);
        }
    }
}

/// An export has a photo once in its year's folder and once in each album's, and only the latter
/// says which album. The one that is imported keeps what the records of all of them say.
#[test]
fn a_photo_in_several_albums_keeps_every_album() {
    use capsule_core::import::group::group_by_stem;

    use crate::import::importers::{ExtractedImport, SourceEntry};

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let files: [(&str, &[u8]); 3] = [
        ("2021/a.jpg", b"it"),
        ("Trip/a.jpg", b"it"),
        ("Best/a.jpg", b"it"),
    ];
    write_files(src.path(), &files);
    let entry = |folder: &str, metadata: ExtractedMetadata| SourceEntry {
        candidate: group_by_stem(&[src.path().join(folder).join("a.jpg")]).remove(0),
        metadata,
    };
    let entries = vec![
        entry("2021", ExtractedMetadata::default()),
        entry(
            "Trip",
            ExtractedMetadata {
                albums: vec!["Trip".to_owned()],
                description: Some("At the lake".to_owned()),
                ..ExtractedMetadata::default()
            },
        ),
        entry(
            "Best",
            ExtractedMetadata {
                albums: vec!["Best".to_owned()],
                favorite: true,
                ..ExtractedMetadata::default()
            },
        ),
    ];
    let index = SourceMetadataIndex::from_extracted(&ExtractedImport {
        entries,
        ..Default::default()
    });
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let summary =
        execute_with_source_metadata(&planned, &mut ws, &config, &index, noop_event, &token)
            .unwrap();
    let (_, asset, copies) = one_import_and_its_copies(&summary);
    assert_eq!(copies.len(), 2);
    let sidecar = &ws.asset(&asset).unwrap().sidecar;
    let tags: Vec<String> = sidecar.tags_user.value().into_iter().collect();
    assert_eq!(tags, ["Best", "Trip"]);
    assert_eq!(sidecar.rating.get().copied(), Some(5));
    assert_eq!(
        sidecar.caption.get().map(String::as_str),
        Some("At the lake")
    );
}

/// Photos of one size that together do not fit in staging are told apart by their starts. Each still
/// gets what the records of its copy say, and none is read a second time: neither a photo of the same
/// size, nor one that is set aside once the copies before it were released.
#[test]
fn copies_too_large_to_wait_together_still_share_their_records() {
    use crate::import::importers::SourceAdapter as _;
    use crate::import::importers::takeout::TakeoutAdapter;

    const HEAD: u64 = 64 * 1024;
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let google = src.path().join("Takeout/Google Photos");
    let (one, two) = (vec![1; 100_000], vec![2; 100_000]);
    // Of one size as well, but they fit together, so both are read for the first of them.
    let (three, four) = (vec![3; 70_000], vec![4; 70_000]);
    let favorite = |name: &str| format!(r#"{{"title":"{name}","favorited":true}}"#).into_bytes();
    write_files(
        &google,
        &[
            ("Photos from 2021/one.jpg", &one),
            ("Photos from 2021/one.jpg.json", &favorite("one.jpg")),
            ("Photos from 2021/two.jpg", &two),
            ("Photos from 2021/two.jpg.json", &favorite("two.jpg")),
            ("Trip/one.jpg", &one),
            ("Trip/metadata.json", br#"{"title":"Trip"}"#),
            ("Best/two.jpg", &two),
            ("Best/metadata.json", br#"{"title":"Best"}"#),
            ("Photos from 2020/three.jpg", &three),
            ("Photos from 2020/four.jpg", &four),
        ],
    );
    let folders = ["Photos from 2021", "Trip", "Best", "Photos from 2020"];
    plan_in_order(&google, &folders);

    let extracted = TakeoutAdapter::new()
        .extract(&[src.path().to_path_buf()])
        .unwrap();
    let index = SourceMetadataIndex::from_extracted(&extracted);
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig::default();
    let planned = plan(&extracted.to_scan_result(), ws.db(), &config).unwrap();
    let summary = execute_batched(
        &planned,
        &mut ws,
        &config,
        &index,
        noop_event,
        &CancellationToken::new(),
        IMPORT_BATCH_SIZE,
        Limits {
            staging: 150_000,
            ..Limits::default()
        },
        &mut (),
    )
    .unwrap();

    assert_eq!(
        (summary.imported_count(), summary.duplicate_count()),
        (4, 2)
    );
    for (name, album) in [("one.jpg", "Trip"), ("two.jpg", "Best")] {
        let asset = became(&summary, &google.join("Photos from 2021").join(name)).0;
        let sidecar = &ws
            .asset(&asset.expect("the year's is first"))
            .unwrap()
            .sidecar;
        let tags: Vec<String> = sidecar.tags_user.value().into_iter().collect();
        assert_eq!(tags, [album], "{name}");
        assert_eq!(sidecar.rating.get().copied(), Some(5), "{name}");
    }
    for (name, read) in [
        ("Photos from 2021/one.jpg", 100_000 + HEAD),
        ("Photos from 2021/two.jpg", 100_000 + HEAD),
        ("Trip/one.jpg", 100_000 + HEAD),
        ("Best/two.jpg", 100_000 + HEAD),
        ("Photos from 2020/three.jpg", 70_000),
        ("Photos from 2020/four.jpg", 70_000),
    ] {
        assert_eq!(faults::bytes_read(&google.join(name)), read, "{name}");
    }
}

/// Where the first folder's JPEG, or its whole pair, cannot be imported, the copies of the second
/// folder are, and the pair is still one stack.
#[test]
fn a_pair_whose_first_copy_fails_is_still_one_stack() {
    let gone: [&[&str]; 3] = [&["x/a.jpg"], &["x/a.arw"], &["x/a.jpg", "x/a.arw"]];
    for gone in gone {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let (jpeg, raw): (&[u8], &[u8]) = (b"the jpeg", b"the raw");
        let files = [
            ("x/a.jpg", jpeg),
            ("x/a.arw", raw),
            ("y/a.jpg", jpeg),
            ("y/a.arw", raw),
        ];
        write_files(src.path(), &files);
        plan_in_order(src.path(), &["x", "y"]);
        let mut ws = signed_workspace(lib_dir.path());
        let summary = import_without(&mut ws, src.path(), gone);
        assert_eq!(summary.imported_count(), 2, "{gone:?}");
        // Nothing of a stack is imported without its primary.
        let failed = if gone.contains(&"x/a.jpg") { 2 } else { 1 };
        assert_eq!(summary.error_count(), failed, "{gone:?}");
        assert_eq!(summary.duplicate_count(), 2 - failed);
        assert_eq!(shown_and_held(&ws), (1, 2), "{gone:?}");
        let shown = &ws.db().query_timeline(0, 10).unwrap()[0];
        let jpeg = capsule_core::crypto::hash::hash_bytes(jpeg).to_hex();
        assert_eq!(shown.hash_sha256, jpeg, "the JPEG stands for the pair");
    }
}

/// A backup that holds only the RAW of a pair and its sidecar holds copies of both, whichever
/// folder is planned first.
#[test]
fn a_sidecar_beside_either_file_of_a_pair_is_a_copy() {
    for order in [["x", "y"], ["y", "x"]] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let (raw, xmp): (&[u8], &[u8]) = (b"the raw", b"<edits/>");
        let files = [
            ("x/a.jpg", b"the jpeg".as_slice()),
            ("x/a.arw", raw),
            ("x/a.xmp", xmp),
            ("y/a.arw", raw),
            ("y/a.xmp", xmp),
        ];
        write_files(src.path(), &files);
        plan_in_order(src.path(), &order);
        let mut ws = signed_workspace(lib_dir.path());
        let summary = import_all(&mut ws, src.path());
        assert_eq!(summary.duplicate_count(), 2, "{order:?}");
        assert_eq!(shown_and_held(&ws), (1, 3), "{order:?}");
    }
}

/// Of three equal sidecars, the one beside a copy of the second photo is a copy of that photo's,
/// not of the first photo's. When the second photo's own fails, the copy is imported in its place.
#[test]
fn a_copy_of_a_sidecar_names_the_one_beside_the_same_photo() {
    for gone in [&[][..], &["q/q.xmp"][..]] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let (jpeg, raw, xmp): (&[u8], &[u8], &[u8]) = (b"q jpeg", b"q raw", b"<preset/>");
        let files = [
            ("p/p.arw", b"p raw".as_slice()),
            ("p/p.xmp", xmp),
            ("q/q.jpg", jpeg),
            ("q/q.arw", raw),
            ("q/q.xmp", xmp),
            ("z/q.jpg", jpeg),
            ("z/q.arw", raw),
            ("z/q.xmp", xmp),
            ("zz/q.arw", raw),
            ("zz/q.xmp", xmp),
        ];
        write_files(src.path(), &files);
        plan_in_order(src.path(), &["p", "q", "z", "zz"]);
        let mut ws = signed_workspace(lib_dir.path());
        let summary = import_without(&mut ws, src.path(), gone);
        let of = |name: &str| became(&summary, &src.path().join(name));

        let first = if gone.is_empty() {
            "q/q.xmp"
        } else {
            "z/q.xmp"
        };
        let (own, _) = of(first);
        let own = own.expect("the photo's own sidecar was imported");
        if gone.is_empty() {
            assert_eq!(of("z/q.xmp"), (None, Some(own)));
        }
        assert_eq!(of("zz/q.xmp"), (None, Some(own)), "{gone:?}");

        let stack = |id: Uuid| {
            let register = ws.asset(&id).unwrap().sidecar.stack_membership.get();
            register.and_then(Option::as_ref).map(|m| m.stack_id)
        };
        let photo = of("q/q.jpg").0.unwrap();
        assert!(stack(photo).is_some());
        let beside = [photo, of("q/q.arw").0.unwrap()];
        assert!(beside.contains(&ws.photo_of(&own).unwrap()), "{gone:?}");
        assert_eq!(stack(own), None, "a sidecar is in no stack");
        let other = of("p/p.xmp").0.unwrap();
        let first = of("p/p.arw").0;
        assert_eq!(ws.photo_of(&other), first, "the first photo keeps its own");
        assert_eq!(ws.asset_ids().len(), 5);
    }
}

/// The copy that is imported takes each field it lacks from the first copy that has it, whether
/// the export has an empty record of it or none.
#[test]
fn a_copy_without_a_record_takes_what_the_others_have() {
    use capsule_core::import::group::group_by_stem;

    use crate::exif::ResolvedCapture;
    use crate::import::importers::{ExtractedImport, FoldSource, GeoPoint, SourceEntry};

    let taken = |at: i64| {
        Some(ResolvedCapture::outside(
            jiff::Timestamp::from_second(at).unwrap(),
        ))
    };
    for has_record in [false, true] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let files: [(&str, &[u8]); 3] = [
            ("1/short.jpg", b"it"),
            ("2/a.jpg", b"it"),
            ("3/a.jpg", b"it"),
        ];
        write_files(src.path(), &files);
        plan_in_order(src.path(), &["1", "2", "3"]);
        let entry = |name: &str, metadata: ExtractedMetadata| SourceEntry {
            candidate: group_by_stem(&[src.path().join(name)]).remove(0),
            metadata,
        };
        let mut entries = vec![
            entry(
                "2/a.jpg",
                ExtractedMetadata {
                    taken_time: taken(1_609_502_400),
                    taken_time_source: FoldSource::Exporter,
                    ..ExtractedMetadata::default()
                },
            ),
            entry(
                "3/a.jpg",
                ExtractedMetadata {
                    taken_time: taken(1_000_000_000),
                    taken_time_source: FoldSource::Exporter,
                    gps: Some(GeoPoint {
                        lat: 21.3,
                        lon: -157.8,
                    }),
                    gps_source: FoldSource::Exporter,
                    original_filename: Some("The long name.jpg".to_owned()),
                    ..ExtractedMetadata::default()
                },
            ),
        ];
        if has_record {
            entries.push(entry("1/short.jpg", ExtractedMetadata::default()));
        }
        let index = SourceMetadataIndex::from_extracted(&ExtractedImport {
            entries,
            ..Default::default()
        });
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig::default();
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        let token = CancellationToken::new();
        let summary =
            execute_with_source_metadata(&planned, &mut ws, &config, &index, noop_event, &token)
                .unwrap();
        let (path, asset, _) = one_import_and_its_copies(&summary);
        assert_eq!(path, src.path().join("1/short.jpg"));
        let sidecar = &ws.asset(&asset).unwrap().sidecar;
        assert_eq!(
            sidecar
                .capture_timestamp
                .parse::<jiff::Timestamp>()
                .unwrap()
                .as_second(),
            1_609_502_400,
            "the first record that has a time"
        );
        assert_eq!(sidecar.gps.as_ref().map(|gps| gps.lat), Some(21.3));
        assert_eq!(
            sidecar.original_filename.as_deref(),
            Some("The long name.jpg")
        );
    }
}

/// The folders right below `src`, each with its album in `ws`.
fn folders_of(ws: &Workspace, src: &Path) -> FolderAlbums {
    let sources = [src.to_path_buf()];
    FolderAlbums::new(&scan(&sources).unwrap(), &sources, &ws.albums()).unwrap()
}

/// Import `src` with its folders as albums and every new asset flagged `cull`.
fn import_folders(ws: &mut Workspace, src: &Path, cull: CullFlag) -> ImportExecutionSummary {
    let config = ImportConfig {
        folders: Some(folders_of(ws, src)),
        cull,
        ..ImportConfig::default()
    };
    let planned = plan(&scan(&[src.to_path_buf()]).unwrap(), ws.db(), &config).unwrap();
    execute(&planned, ws, &config, noop_event, &CancellationToken::new()).unwrap()
}

/// Each folder's files are in the album of its name, a stack whole, and a loose one in the default
/// album. Every new asset has the flag, and the run after makes no album and changes no asset.
#[test]
fn folders_become_albums_once_and_only_new_assets_are_flagged() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let files = [
        ("a/1.jpg", b"one".as_slice()),
        ("a/deep/2.jpg", b"two"),
        ("b/3.arw", b"three raw"),
        ("b/3.jpg", b"three jpeg"),
        ("4.jpg", b"four"),
    ];
    write_files(src.path(), &files);
    let mut ws = signed_workspace(lib_dir.path());
    let held_album = ws.create_album("a").unwrap();
    let summary = import_folders(&mut ws, src.path(), CullFlag::Pick);

    let album_of = |ws: &Workspace, name: &str| {
        let id = became(&summary, &src.path().join(name)).0.unwrap();
        assert_eq!(ws.cull_flag(&id), CullFlag::Pick, "{name}");
        ws.asset(&id).unwrap().album_id
    };
    assert_eq!(album_of(&ws, "a/1.jpg"), held_album);
    assert_eq!(album_of(&ws, "a/deep/2.jpg"), held_album);
    let made = album_of(&ws, "b/3.arw");
    assert_eq!(ws.album_name(&made), Some("b"));
    assert_eq!(album_of(&ws, "b/3.jpg"), made);
    assert_eq!(album_of(&ws, "4.jpg"), ws.default_album_id());
    let raw = became(&summary, &src.path().join("b/3.arw")).0.unwrap();
    assert!(
        ws.asset(&raw).unwrap().stack.is_some(),
        "the pair is one stack"
    );
    for id in ws.asset_ids() {
        assert_eq!(ws.asset(&id).unwrap().chain.records().len(), 1, "one write");
    }

    let albums = ws.albums().len();
    let again = import_folders(&mut ws, src.path(), CullFlag::Reject);
    assert_eq!((again.imported_count(), again.duplicate_count()), (0, 5));
    assert_eq!(ws.albums().len(), albums);
    assert_eq!(ws.assets_by_cull(CullFlag::Pick).len(), 5);
}

/// A RAW that is moved into the library, with the folders as albums, joins its JPEG that was hidden
/// before, in the album of its folder, and is hidden with it. A newer copy of the JPEG elsewhere does not
/// part them.
#[test]
fn a_relocated_raw_joins_its_hidden_jpeg_in_the_album_of_its_folder() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    let import = |ws: &mut Workspace| {
        let config = ImportConfig {
            import_mode: ImportMode::Relocate,
            folders: Some(folders_of(ws, src.path())),
            ..ImportConfig::default()
        };
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        execute(&planned, ws, &config, noop_event, &CancellationToken::new()).unwrap()
    };
    write_files(src.path(), &[("Trip/a.jpg", b"the jpeg")]);
    assert_eq!(import(&mut ws).imported_count(), 1);
    let jpeg = ws.asset_ids()[0];
    let trip = ws.asset(&jpeg).unwrap().album_id;
    assert_eq!(ws.album_name(&trip), Some("Trip"));
    ws.apply_bulk(&[jpeg], BulkVerb::Hide, false).unwrap();

    let files = [
        ("Trip/a.jpg", b"the jpeg".as_slice()),
        ("Trip/a.arw", b"the raw"),
        ("Unsorted/a.jpg", b"the jpeg"),
    ];
    write_files(src.path(), &files);
    plan_in_order(src.path(), &["Unsorted", "Trip"]);
    let summary = import(&mut ws);
    assert_eq!(summary.imported_count(), 1);
    let raw = became(&summary, &src.path().join("Trip/a.arw")).0.unwrap();
    assert!(!src.path().join("Trip/a.arw").exists(), "it was moved");

    assert_eq!(ws.asset(&raw).unwrap().album_id, trip);
    let stack = |id| ws.stack_place(id).map(|place| place.stack_id);
    assert!(stack(&raw).is_some() && stack(&raw) == stack(&jpeg));
    let marked = ws.asset(&raw).unwrap().sidecar.hidden.get();
    assert_eq!(marked, Some(&true));
    assert!(ws.db().query_timeline(0, 10).unwrap().is_empty());
    let named = ws.albums().into_iter().any(|(_, name)| name == "Unsorted");
    assert!(!named, "a folder of doubles makes no album");
}

/// A folder of copies makes no album, unless the first copy fails and one of them is imported.
#[test]
fn an_album_is_made_only_for_a_file_that_goes_into_it() {
    for first_fails in [false, true] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        write_files(src.path(), &[("a/1.jpg", b"one"), ("b/1.jpg", b"one")]);
        plan_in_order(src.path(), &["a", "b"]);
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig {
            folders: Some(folders_of(&ws, src.path())),
            ..ImportConfig::default()
        };
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        if first_fails {
            fs::remove_file(src.path().join("a/1.jpg")).unwrap();
        }
        let token = CancellationToken::new();
        execute(&planned, &mut ws, &config, noop_event, &token).unwrap();

        let id = ws.asset_ids()[0];
        assert_eq!(ws.asset_ids().len(), 1);
        let into = ws.asset(&id).unwrap().album_id;
        let expected = if first_fails { "b" } else { "a" };
        assert_eq!(ws.album_name(&into), Some(expected));
        let has = |album: &str| ws.albums().iter().any(|(_, name)| name == album);
        assert_eq!((has("a"), has("b")), (!first_fails, first_fails));
    }
}

/// A file that is gone, or that opens and cannot be read, makes no album, in memory or on disk. A
/// later file of the folder that can be read does.
#[test]
fn a_file_that_cannot_be_read_makes_no_album() {
    for (unreadable_folder, second_file) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        write_files(src.path(), &[("a/1.jpg", b"one"), ("2.jpg", b"two")]);
        if second_file {
            write_files(src.path(), &[("a/3.jpg", b"three")]);
        }
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig {
            folders: Some(folders_of(&ws, src.path())),
            ..ImportConfig::default()
        };
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        let bad = src.path().join("a/1.jpg");
        fs::remove_file(&bad).unwrap();
        if unreadable_folder {
            // A folder opens as a file does, and refuses the read.
            fs::create_dir(&bad).unwrap();
        }
        let token = CancellationToken::new();
        let summary = execute(&planned, &mut ws, &config, noop_event, &token).unwrap();

        let imported = 1 + usize::from(second_file);
        assert_eq!(
            (summary.imported_count(), summary.error_count()),
            (imported, 1)
        );
        let named_a = |ws: &Workspace| ws.albums().iter().filter(|(_, name)| name == "a").count();
        assert_eq!(named_a(&ws), usize::from(second_file));
        drop(ws);
        let kdf = Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        };
        let ws = Workspace::open(lib_dir.path(), b"passphrase", kdf).unwrap();
        assert_eq!(named_a(&ws), usize::from(second_file), "reopened");
        assert_eq!(ws.asset_ids().len(), imported);
    }
}

/// A RAW and its JPEG that lie apart under one folder are one stack, in the album of the folder that has
/// them together, whichever is newer and also when that one has a new file besides.
#[test]
fn a_pair_apart_in_one_album_is_stacked_by_its_copy_in_another_folder() {
    let pair: [(&str, &[u8]); 4] = [
        ("x/raw/1.arw", b"the raw"),
        ("x/jpg/1.jpg", b"the jpeg"),
        ("y/1.arw", b"the raw"),
        ("y/1.jpg", b"the jpeg"),
    ];
    for sidecar in [false, true] {
        for x_first in [true, false] {
            let src = TempDir::new().unwrap();
            let lib_dir = TempDir::new().unwrap();
            write_files(src.path(), &pair);
            if sidecar {
                write_files(src.path(), &[("y/1.xmp", b"<x/>")]);
            }
            let mut order = vec!["x/raw", "x/jpg", "y"];
            if !x_first {
                order.rotate_right(1);
            }
            plan_in_order(src.path(), &order);
            let mut ws = signed_workspace(lib_dir.path());
            let summary = import_folders(&mut ws, src.path(), CullFlag::Neutral);
            assert_eq!(summary.duplicate_count(), 2);

            let stacks: Vec<_> = pair[2..]
                .iter()
                .map(|(name, _)| {
                    let id = became(&summary, &src.path().join(name)).0.unwrap();
                    let asset = ws.asset(&id).unwrap();
                    assert_eq!(ws.album_name(&asset.album_id), Some("y"));
                    let stack = asset.sidecar.stack_membership.get();
                    stack.and_then(Option::as_ref).map(|stack| stack.stack_id)
                })
                .collect();
            assert!(stacks[0].is_some(), "sidecar {sidecar}, x first {x_first}");
            assert_eq!(stacks[0], stacks[1]);
        }
    }
}

/// Where the album of a folder cannot be made, each of its files is reported as failed, and the
/// other files are imported.
#[test]
fn a_folder_whose_album_cannot_be_made_fails_alone() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    write_files(src.path(), &[("a/1.jpg", b"one"), ("2.jpg", b"two")]);
    let mut ws = signed_workspace(lib_dir.path());
    let config = ImportConfig {
        folders: Some(folders_of(&ws, src.path())),
        ..ImportConfig::default()
    };
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    // The keystore cannot replace a folder.
    let keystore = lib_dir.path().join(".library").join("albums.cbor");
    assert!(
        keystore.is_file(),
        "the keystore is where this test breaks it"
    );
    let kept = fs::read(&keystore).unwrap();
    fs::remove_file(&keystore).unwrap();
    fs::create_dir_all(keystore.join("in the way")).unwrap();
    let token = CancellationToken::new();
    let summary = execute(&planned, &mut ws, &config, noop_event, &token).unwrap();
    fs::remove_dir_all(&keystore).unwrap();
    fs::write(&keystore, kept).unwrap();

    assert_eq!((summary.imported_count(), summary.error_count()), (1, 1));
    let failed = summary.outcomes.iter().find_map(|(path, outcome)| {
        matches!(outcome, ImportOutcome::CorruptUnreadable(_)).then_some(path)
    });
    assert_eq!(failed, Some(&src.path().join("a/1.jpg")));

    // Nothing is left of the attempt, so the next run makes the one album.
    let named_a = |ws: &Workspace| ws.albums().iter().filter(|(_, name)| name == "a").count();
    assert_eq!(named_a(&ws), 0);
    let summary = import_folders(&mut ws, src.path(), CullFlag::Neutral);
    assert_eq!((summary.imported_count(), named_a(&ws)), (1, 1));
}

/// An album whose keys are stored and whose label record is not is used, not made again.
#[test]
fn an_album_without_its_label_record_takes_the_files() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    write_files(src.path(), &[("a/1.jpg", b"one"), ("a/2.jpg", b"two")]);
    let mut ws = signed_workspace(lib_dir.path());
    let records = lib_dir.path().join(".library/docs/albums");
    fs::remove_dir_all(&records).unwrap();
    fs::write(&records, b"in the way").unwrap();
    let summary = import_folders(&mut ws, src.path(), CullFlag::Neutral);
    assert_eq!((summary.imported_count(), summary.error_count()), (2, 0));
    let albums = ws.albums();
    assert_eq!(albums.iter().filter(|(_, name)| name == "a").count(), 1);
}

/// How many threads read ahead, and how little memory they have, changes nothing of what is kept: the
/// outcomes come in the order of the plan, every asset has the same pictures, and a later asset has a
/// later id.
#[test]
fn what_is_kept_does_not_depend_on_the_threads() {
    use capsule_core::crypto::provenance::DerivativeRole;

    use crate::lifecycle::derivative_fixtures::jpeg;

    let src = TempDir::new().unwrap();
    for n in 0..12_u32 {
        let photo = jpeg(300 + 40 * (12 - n), 40 + n, None);
        fs::write(src.path().join(format!("{n:02}.jpg")), photo).unwrap();
    }
    fs::write(src.path().join("large.jpg"), jpeg(3200, 40, None)).unwrap();
    fs::write(src.path().join("broken.jpg"), b"no picture").unwrap();
    fs::write(src.path().join("clip.mov"), b"no video").unwrap();

    let import = |limits| {
        let lib_dir = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib_dir.path());
        let config = ImportConfig::default();
        let plan = plan(
            &scan(&[src.path().to_path_buf()]).unwrap(),
            ws.db(),
            &config,
        )
        .unwrap();
        let summary = execute_batched(
            &plan,
            &mut ws,
            &config,
            &SourceMetadataIndex::empty(),
            noop_event,
            &CancellationToken::new(),
            IMPORT_BATCH_SIZE,
            limits,
            &mut (),
        )
        .unwrap();
        assert_eq!(summary.previews_to_make(), 0);
        let mut last = Uuid::nil();
        let kept: Vec<_> = summary
            .outcomes
            .iter()
            .map(|(path, outcome)| {
                let ImportOutcome::Imported {
                    asset_id,
                    derivatives,
                    preview_to_make,
                    ..
                } = outcome
                else {
                    panic!("{} is imported, not {outcome:?}", path.display());
                };
                assert!(*asset_id > last, "ids follow the plan");
                last = *asset_id;
                assert!(!preview_to_make);
                let picture = |role| {
                    let stored = ws.stored_derivative(asset_id, role).unwrap();
                    stored.map(|stored| stored.bytes)
                };
                let preview = picture(DerivativeRole::Preview);
                let thumbnail = picture(DerivativeRole::Thumbnail);
                (path.clone(), *derivatives, preview, thumbnail)
            })
            .collect();
        kept
    };
    let alone = import(Limits {
        threads: 1,
        memory: 0,
        staging: 0,
    });
    assert_eq!(alone.iter().filter(|(.., t)| t.is_some()).count(), 13);
    let previews = alone.iter().filter(|(_, _, preview, _)| preview.is_some());
    assert_eq!(previews.count(), 1, "that of the large photo");
    for limits in [
        Limits {
            threads: 8,
            memory: 0,
            staging: 0,
        },
        Limits {
            threads: 8,
            memory: 4 << 30,
            staging: 4 << 30,
        },
    ] {
        assert!(import(limits) == alone, "{limits:?}");
    }
}

/// The time and place in the primary file of a group go before what an exporter's record says of the
/// others. Where it cannot be read, none of them is signed with the record's (pipeline S10).
#[test]
fn a_group_waits_for_a_primary_file_that_does_not_read() {
    use capsule_core::import::group::group_by_stem;

    use crate::import::ImportRecords;
    use crate::import::importers::{ExtractedImport, SourceEntry};
    use crate::import::steady::faults::{Op, fail};

    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(src.path(), &[("a.jpg", b"jpeg")]);
    let run = |ws: &mut Workspace| {
        let config = ImportConfig {
            known: ImportRecords::of(lib_dir.path()).known_sources().unwrap(),
            ..ImportConfig::default()
        };
        let files = ["a.jpg", "a.dng"].map(|name| src.path().join(name));
        let files: Vec<_> = files.into_iter().filter(|path| path.exists()).collect();
        let extracted = ExtractedImport {
            entries: vec![SourceEntry {
                candidate: group_by_stem(&files).remove(0),
                metadata: ExtractedMetadata::default(),
            }],
            embedded_unread: true,
            ..Default::default()
        };
        let index = SourceMetadataIndex::from_extracted(&extracted);
        let planned = plan(&extracted.to_scan_result(), ws.db(), &config).unwrap();
        let primary = planned.actions[0].0.primary_path().clone();
        let token = CancellationToken::new();
        let summary =
            execute_with_source_metadata(&planned, ws, &config, &index, noop_event, &token);
        (primary, summary.unwrap())
    };
    let (jpeg, summary) = run(&mut ws);
    assert_eq!(summary.imported_count(), 1);
    write_files(src.path(), &[("a.dng", b"raw")]);
    // The JPEG is as the first run recorded it, and is read for its time and place alone.
    fail(&jpeg, Op::Open, 4);
    let (primary, summary) = run(&mut ws);
    assert_eq!(primary, jpeg);
    assert_eq!(
        (summary.imported_count(), summary.error_count()),
        (0, 1),
        "{summary:?}"
    );
    let (_, summary) = run(&mut ws);
    assert_eq!(summary.imported_count(), 1, "{summary:?}");
}

/// The second half of a pair that comes late and cannot be stacked is in the library and shows, the
/// run names what is not in the stack, and the same import stacks them later. A pair that a person
/// took apart stays apart.
#[test]
fn a_late_half_that_cannot_be_stacked_is_named_and_stacked_by_the_next_import() {
    for (first, late, apart) in [
        ("1.jpg", "1.arw", &["1.arw", "1.jpg"][..]),
        ("1.arw", "1.jpg", &["1.arw"]),
    ] {
        let src = TempDir::new().unwrap();
        let lib_dir = TempDir::new().unwrap();
        let mut ws = signed_workspace(lib_dir.path());
        write_files(src.path(), &[(first, first.as_bytes())]);
        assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
        let broken = Unwritable::make(&ws, &ws.asset_ids()[0]);
        write_files(src.path(), &[(late, late.as_bytes())]);
        for (imported, held) in [(1, 1), (0, 2)] {
            let summary = import_all(&mut ws, src.path());
            let counts = (summary.imported_count(), summary.duplicate_count());
            assert_eq!(counts, (imported, held));
            assert_eq!(summary.error_count(), 0);
            let mut named: Vec<_> = summary.not_joined.iter().map(|file| &file.path).collect();
            named.sort();
            if imported == 1 {
                let apart: Vec<_> = apart.iter().map(|name| src.path().join(name)).collect();
                assert_eq!(named, apart.iter().collect::<Vec<_>>());
            }
            assert!(
                named.contains(&&src.path().join(first)),
                "{late}: {named:?}"
            );
            for file in &summary.not_joined {
                assert_eq!(file.kind, JoinKind::Stack);
                assert!(ws.asset(&file.asset_id).is_some() && !file.reason.is_empty());
            }
            assert_eq!(ws.db().query_timeline(0, 10).unwrap().len(), 2, "both show");
        }

        broken.mend();
        assert_eq!(import_all(&mut ws, src.path()).not_joined, []);
        let visible = ws.db().query_timeline(0, 10).unwrap();
        assert_eq!(visible.len(), 1, "{late} joined the stack");
        let stack = visible[0].stack_id.clone().expect("a stack");
        assert_eq!(ws.db().list_stack_members(&stack).unwrap().len(), 2);
        let records = |ws: &Workspace| -> usize {
            let ids = ws.asset_ids().into_iter();
            ids.map(|id| ws.asset(&id).unwrap().chain.records().len())
                .sum()
        };
        let signed = records(&ws);
        import_all(&mut ws, src.path());
        assert_eq!(records(&ws), signed, "nothing more is signed");

        for id in ws.asset_ids() {
            ws.set_stack_membership(&id, None).unwrap();
            assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
        }
        import_all(&mut ws, src.path());
        for id in ws.asset_ids() {
            let membership = ws.asset(&id).unwrap().sidecar.stack_membership.get();
            assert_eq!(membership, Some(&None), "taken apart on purpose");
        }
    }
}

/// A person can take the one file out of a stack that the other never got into. The import then leaves
/// both alone.
#[test]
fn a_half_that_was_taken_out_is_not_stacked_with_the_one_that_was_missed() {
    let is_in_stack = |ws: &Workspace, id: &Uuid| {
        let membership = ws.asset(id).unwrap().sidecar.stack_membership.get();
        membership.is_some_and(Option::is_some)
    };
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(src.path(), &[("1.arw", b"1.arw")]);
    import_all(&mut ws, src.path());
    let raw = ws.asset_ids()[0];
    let broken = Unwritable::make(&ws, &raw);
    write_files(src.path(), &[("1.jpg", b"1.jpg")]);
    assert_eq!(import_all(&mut ws, src.path()).not_joined.len(), 1);
    let ids = ws.asset_ids();
    let jpeg = *ids.iter().find(|id| **id != raw).unwrap();
    assert!(is_in_stack(&ws, &jpeg) && !is_in_stack(&ws, &raw));

    ws.set_stack_membership(&jpeg, None).unwrap();
    broken.mend();
    assert_eq!(import_all(&mut ws, src.path()).not_joined, []);
    assert!(!is_in_stack(&ws, &jpeg) && !is_in_stack(&ws, &raw));
}

/// An empty file is neither imported nor a copy of another one, in no mode. The files beside it
/// import, and once it is copied whole it joins them (issue #2106).
#[test]
fn an_empty_file_stays_and_joins_its_group_once_it_is_whole() {
    let files: [(&str, &[u8]); 6] = [
        ("pair.arw", b"raw"),
        ("pair.jpg", b""),
        ("clip.mp4", b""),
        ("zeros.heic", &[0; 9_000]),
        ("alone.jpg", b""),
        ("alone.xmp", b"<x/>"),
    ];
    for import_mode in [ImportMode::Copy, ImportMode::Move, ImportMode::Relocate] {
        if import_mode == ImportMode::Relocate && !cfg!(unix) {
            continue;
        }
        let dir = TempDir::new().unwrap();
        let (src, lib) = (dir.path().join("src"), dir.path().join("lib"));
        fs::create_dir(&src).unwrap();
        let mut ws = signed_workspace(&lib);
        write_files(&src, &files);
        let config = ImportConfig {
            import_mode,
            ..ImportConfig::default()
        };
        let import = |ws: &mut Workspace| {
            let scan = scan(std::slice::from_ref(&src)).unwrap();
            let plan = plan(&scan, ws.db(), &config).unwrap();
            execute(&plan, ws, &config, noop_event, &CancellationToken::new()).unwrap()
        };
        for run in 0..2 {
            let summary = import(&mut ws);
            let counts = (
                summary.imported_count(),
                summary.empty_count(),
                summary.beside_empty_count(),
                summary.error_count(),
            );
            assert_eq!(counts, (usize::from(run == 0), 4, 1, 0), "{import_mode:?}");
            let is_told = |(path, outcome): &(PathBuf, ImportOutcome)| {
                matches!(outcome, ImportOutcome::DuplicateSkipped { .. })
                    && !path.ends_with("pair.arw")
            };
            assert!(!summary.outcomes.iter().any(is_told), "{import_mode:?}");
        }
        for (name, bytes) in &files[1..] {
            assert_eq!(fs::read(src.join(name)).unwrap(), *bytes, "{import_mode:?}");
        }
        // A record says why in the words that every reader of it knows.
        let records = crate::import::ImportRecords::of(&lib);
        let last = records
            .run(*records.run_ids().unwrap().last().unwrap())
            .unwrap();
        let clip = last
            .files
            .iter()
            .find(|file| file.path.ends_with("clip.mp4"));
        let clip = clip.unwrap();
        assert_eq!(clip.outcome, crate::import::RecordedOutcome::LeftInPlace);
        assert_eq!(
            clip.reason.as_deref(),
            Some("empty (0 bytes), probably a failed copy")
        );

        write_files(
            &src,
            &[
                ("pair.jpg", b"jpeg"),
                ("alone.jpg", b"alone"),
                ("clip.mp4", b"clip"),
            ],
        );
        let summary = import(&mut ws);
        assert_eq!((summary.imported_count(), summary.empty_count()), (4, 1));
        assert_eq!(summary.not_joined, []);
        // The pair is one photo, and the sidecar is with its own.
        assert_eq!(shown_and_held(&ws), (3, 5), "{import_mode:?}");
    }
}

/// Every file that a failed copy left has the same bytes, so the one the library holds may be of
/// another photo. It is not stacked with the photo beside its copy.
#[test]
fn an_empty_file_of_another_folder_is_not_stacked_with_held_files() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    // An earlier version imported it.
    write_files(src.path(), &[("a/IMG_1.arw", b"")]);
    let album = ws.default_album_id();
    let old = src.path().join("a/IMG_1.arw");
    ws.import_asset_with(album, &old, &SignedImportOptions::default())
        .unwrap();
    write_files(src.path(), &[("b/IMG_1.jpg", b"the jpeg")]);
    import_all(&mut ws, src.path());
    write_files(src.path(), &[("b/IMG_1.arw", b"")]);
    let summary = import_all(&mut ws, src.path());
    assert_eq!((summary.imported_count(), summary.empty_count()), (0, 2));
    assert_eq!(summary.duplicate_count(), 1, "the JPEG, and no empty file");
    assert_eq!(summary.not_joined, []);
    assert_eq!(shown_and_held(&ws), (2, 2));

    // Nor when a sidecar beside them is new.
    write_files(src.path(), &[("b/IMG_1.xmp", b"<x/>")]);
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
    assert_eq!(shown_and_held(&ws), (2, 3));
}

/// Two files that could not be stacked are stacked by an import in which only their sidecar is new,
/// and stay apart in it when a person took them apart.
#[test]
fn a_new_sidecar_brings_the_pair_beside_it_together() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(src.path(), &[("1.jpg", b"the jpeg")]);
    import_all(&mut ws, src.path());
    let broken = Unwritable::make(&ws, &ws.asset_ids()[0]);
    write_files(src.path(), &[("1.arw", b"the raw")]);
    assert!(!import_all(&mut ws, src.path()).not_joined.is_empty());
    broken.mend();
    assert_eq!(shown_and_held(&ws), (2, 2));

    write_files(src.path(), &[("1.xmp", b"<x/>")]);
    let summary = import_all(&mut ws, src.path());
    assert_eq!((summary.imported_count(), summary.not_joined), (1, vec![]));
    assert_eq!(shown_and_held(&ws), (1, 3));

    for id in ws.asset_ids() {
        if ws.asset(&id).unwrap().sidecar.photo().is_none() {
            ws.set_stack_membership(&id, None).unwrap();
        }
    }
    write_files(src.path(), &[("1.jpg.xmp", b"<y/>")]);
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
    assert_eq!(shown_and_held(&ws), (2, 4));
}

/// A new file of a photograph makes one stack of all its files, also of those that a person took out.
#[test]
fn a_new_file_stacks_a_pair_that_was_taken_apart() {
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(src.path(), &[("1.jpg", b"the jpeg"), ("1.arw", b"the raw")]);
    import_all(&mut ws, src.path());
    for id in ws.asset_ids() {
        ws.set_stack_membership(&id, None).unwrap();
    }
    import_all(&mut ws, src.path());
    assert_eq!(shown_and_held(&ws), (2, 2));

    write_files(src.path(), &[("1.heic", b"the heic")]);
    assert_eq!(import_all(&mut ws, src.path()).imported_count(), 1);
    assert_eq!(shown_and_held(&ws), (1, 3));
}

/// The names of the photos that the library shows. Each stack has one member that stands for it, and
/// the registers and the index agree on which.
pub(crate) fn shown_names(ws: &Workspace) -> Vec<String> {
    shown_by(ws.db(), &registers(ws))
}

/// Each asset with its name and its place in a stack.
type Registers = Vec<(Uuid, String, Option<(Uuid, StackRole)>)>;

fn registers(ws: &Workspace) -> Registers {
    let of = |id: Uuid| {
        let sidecar = &ws.asset(&id).unwrap().sidecar;
        let stack = sidecar.stack_membership.get().and_then(Option::as_ref);
        let name = sidecar.original_filename.clone().unwrap();
        (id, name, stack.map(|stack| (stack.stack_id, stack.role)))
    };
    ws.asset_ids().into_iter().map(of).collect()
}

fn shown_by(db: &crate::db::DatabaseDriver, registers: &Registers) -> Vec<String> {
    let mut stacks = std::collections::BTreeMap::<Uuid, Vec<(String, StackRole)>>::new();
    for (id, _, stack) in registers {
        if let Some((stack, role)) = stack {
            let members = stacks.entry(*stack).or_default();
            members.push((id.to_string(), *role));
        }
    }
    for (stack, members) in stacks {
        let rows = db.list_stack_members(&stack.to_string()).unwrap();
        assert_eq!(rows.len(), members.len());
        let rows = rows.into_iter().filter(|row| row.member_role == "primary");
        let indexed: Vec<String> = rows.map(|row| row.asset_id).collect();
        let signed = members.into_iter();
        let signed = signed.filter(|(_, role)| *role == StackRole::Primary);
        let signed: Vec<String> = signed.map(|(id, _)| id).collect();
        assert_eq!(signed.len(), 1, "one member stands for a stack");
        assert_eq!(signed, indexed);
    }
    let timeline = db.query_timeline(0, 100).unwrap();
    let name = |id: &str| {
        let mut of = registers.iter().filter(|(of, ..)| of.to_string() == id);
        of.next().unwrap().1.clone()
    };
    let mut names: Vec<String> = timeline.iter().map(|row| name(&row.uuid)).collect();
    names.sort();
    names
}

/// [`shown_names`], which an index that is made again from the files shows too.
pub(crate) fn shown_for_good(ws: Workspace) -> Vec<String> {
    let (names, registers) = (shown_names(&ws), registers(&ws));
    let root = ws.root().to_owned();
    drop(ws);
    fs::remove_file(root.join("index/library.sqlite")).unwrap();
    let library = crate::library::open_library(&root).unwrap();
    crate::library::rebuild_index(&library).unwrap();
    assert_eq!(shown_by(&library.db, &registers), names, "a rebuilt index");
    names
}

/// A HEIC, a RAW and a JPEG of one name, by the run that finds each, with a video of the name and
/// edits of two of them.
pub(crate) const TRIPLES: [[&[&str]; 3]; 10] = [
    [&["heic", "arw", "jpg"], &[], &[]],
    [&["heic", "arw"], &["jpg"], &[]],
    [&["heic", "jpg"], &["arw"], &[]],
    [&["arw", "jpg"], &["heic"], &[]],
    [&["heic"], &["arw", "jpg"], &[]],
    [&["arw"], &["heic", "jpg"], &[]],
    [&["jpg"], &["heic", "arw"], &[]],
    [&["heic"], &["arw"], &["jpg"]],
    [&["arw"], &["heic"], &["jpg"]],
    [&["jpg"], &["arw"], &["heic"]],
];

/// Import the files of each of [`TRIPLES`] by `import`, and see that the JPEG stands for them.
pub(crate) fn assert_the_jpeg_stands(import: impl Fn(&mut Workspace, &Path)) {
    for runs in TRIPLES {
        let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = signed_workspace(lib_dir.path());
        write_files(src.path(), &[("a.mov", b"a video"), ("a.jpg.dop", b"edit")]);
        for run in runs.iter().filter(|run| !run.is_empty()) {
            for ext in *run {
                write_files(src.path(), &[(&format!("a.{ext}"), ext.as_bytes())]);
                if *ext == "arw" {
                    write_files(src.path(), &[("a.xmp", b"<x/>")]);
                }
            }
            import(&mut ws, src.path());
        }
        assert_eq!(ws.asset_ids().len(), 6, "{runs:?}");
        assert_eq!(shown_for_good(ws), ["a.jpg", "a.mov"], "{runs:?}");
    }
}

/// Three files of one photograph are shown once, by the JPEG, whichever run finds each of them.
#[test]
fn the_jpeg_stands_for_a_heic_and_a_raw_in_every_order_of_runs() {
    assert_the_jpeg_stands(|ws, src| {
        import_all(ws, src);
        for id in ws.asset_ids() {
            assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
        }
    });
}

/// The JPEG of another folder takes the place of a HEIC that is not beside it, and a HEIC takes the
/// place of no JPEG.
#[test]
fn a_file_of_another_folder_stands_by_the_same_rule() {
    for (first, second) in [("heic", "jpg"), ("jpg", "heic")] {
        let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut ws = signed_workspace(lib_dir.path());
        for (folder, ext) in [("x", first), ("y", second)] {
            write_files(
                src.path(),
                &[
                    (&format!("{folder}/a.arw"), b"raw"),
                    (&format!("{folder}/a.{ext}"), ext.as_bytes()),
                ],
            );
            import_all(&mut ws, &src.path().join(folder));
        }
        assert_eq!(ws.asset_ids().len(), 3);
        assert_eq!(shown_names(&ws), ["a.jpg"], "{first}, then {second}");
    }
}

/// The still of a Live Photo stays the one that is shown.
#[test]
fn a_jpeg_does_not_take_the_place_of_a_live_photo() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    let id = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
    let (still, clip) = (iphone_heic(id), iphone_mov(id));
    write_files(src.path(), &[("x/a.heic", &still), ("x/a.mov", &clip)]);
    import_all(&mut ws, &src.path().join("x"));
    assert_eq!(shown_names(&ws), ["a.heic"]);
    let pair = [
        ("y/a.heic", &*still),
        ("y/a.arw", b"raw"),
        ("y/a.jpg", b"j"),
    ];
    write_files(src.path(), &pair);
    import_all(&mut ws, &src.path().join("y"));
    assert_eq!(ws.asset_ids().len(), 4);
    assert_eq!(shown_names(&ws), ["a.heic"]);
}

/// The first member that is imported stands for its stack, so none is hidden behind a file that
/// could not be imported.
#[test]
fn the_first_imported_member_stands_for_the_stack() {
    let one = [("id".to_owned(), MemberRole::Primary)];
    for (is_stacked, declared, imported, role) in [
        (true, MemberRole::Primary, &[][..], MemberRole::Primary),
        (true, MemberRole::Raw, &[][..], MemberRole::Primary),
        (true, MemberRole::Primary, &one, MemberRole::Alternate),
        (true, MemberRole::Raw, &one, MemberRole::Raw),
        (true, MemberRole::Sidecar, &[][..], MemberRole::Sidecar),
        (false, MemberRole::Raw, &[][..], MemberRole::Raw),
        (false, MemberRole::Primary, &one, MemberRole::Primary),
    ] {
        assert_eq!(role_in_stack(is_stacked, declared, imported), role);
    }
}

/// Import `sources` with their folders as albums, and stop after `candidates` of them.
fn import_folders_until(
    ws: &mut Workspace,
    sources: &[PathBuf],
    candidates: usize,
) -> ImportExecutionSummary {
    let scanned = scan(sources).unwrap();
    let config = ImportConfig {
        folders: Some(FolderAlbums::new(&scanned, sources, &ws.albums()).unwrap()),
        ..ImportConfig::default()
    };
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let token = CancellationToken::new();
    let done = std::cell::Cell::new(0);
    let on_event = |event| {
        if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
            done.set(done.get() + 1);
            if done.get() == candidates {
                token.cancel();
            }
        }
    };
    execute(&planned, ws, &config, on_event, &token).unwrap()
}

/// The name of the album of each file by the name it had, and how many files each stack has.
fn albums_and_stacks(ws: &Workspace) -> (Vec<(String, String)>, Vec<usize>) {
    let mut albums = Vec::new();
    let mut stacks: HashMap<Uuid, usize> = HashMap::new();
    for id in ws.asset_ids() {
        let asset = ws.asset(&id).unwrap();
        let album = ws.album_name(&asset.album_id).unwrap().to_owned();
        albums.push((asset.sidecar.original_filename.clone().unwrap(), album));
        if let Some(Some(stack)) = asset.sidecar.stack_membership.get() {
            *stacks.entry(stack.stack_id).or_default() += 1;
        }
    }
    albums.sort_unstable();
    (albums, stacks.into_values().collect())
}

fn owned(albums: &[(&str, &str)]) -> Vec<(String, String)> {
    let albums = albums.iter();
    albums
        .map(|(file, album)| ((*file).to_owned(), (*album).to_owned()))
        .collect()
}

/// #2158: a newer copy of one file of a pair, in another folder, does not take it away from the other:
/// in any order of the sources, and also when the import is stopped after any candidate.
#[test]
fn a_newer_copy_in_another_folder_does_not_part_a_pair() {
    for copied in ["1.jpg", "1.arw"] {
        for reversed in [false, true] {
            for stop_after in [1, 2, 3, usize::MAX] {
                let src = TempDir::new().unwrap();
                let lib_dir = TempDir::new().unwrap();
                let copy = format!("unsorted/copies/{copied}");
                let bytes: &[u8] = if copied == "1.jpg" {
                    b"jpeg"
                } else {
                    b"the raw"
                };
                write_files(
                    src.path(),
                    &[
                        ("sorted/norway/1.arw", b"the raw"),
                        ("sorted/norway/1.jpg", b"jpeg"),
                        (&copy, bytes),
                        ("unsorted/copies/2.jpg", b"another"),
                    ],
                );
                plan_in_order(src.path(), &["unsorted/copies", "sorted/norway"]);
                let mut sources = ["sorted", "unsorted"].map(|name| src.path().join(name));
                if reversed {
                    sources.reverse();
                }
                let mut ws = signed_workspace(lib_dir.path());
                let first = import_folders_until(&mut ws, &sources, stop_after);
                let second = import_folders_until(&mut ws, &sources, usize::MAX);
                let when = format!("{copied}, {reversed}, stopped after {stop_after}");
                assert_eq!(first.not_joined, [], "{when}");
                assert_eq!(second.not_joined, [], "{when}");
                let expected = [
                    ("1.arw", "norway"),
                    ("1.jpg", "norway"),
                    ("2.jpg", "copies"),
                ];
                assert_eq!(
                    albums_and_stacks(&ws),
                    (owned(&expected), vec![2]),
                    "{when}"
                );
            }
        }
    }
}

/// A pair that is parted all the same is named once: the copy came in before, two groups share a file,
/// or a copy stands in for a file of the pair that could not be imported.
#[test]
fn a_pair_that_is_parted_is_named_once() {
    let parted = |ws: &mut Workspace, src: &Path, spoil: &dyn Fn()| {
        let sources = [src.to_path_buf()];
        let scanned = scan(&sources).unwrap();
        let config = ImportConfig {
            folders: Some(folders_of(ws, src)),
            ..ImportConfig::default()
        };
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        spoil();
        let token = CancellationToken::new();
        let summary = execute(&planned, ws, &config, noop_event, &token).unwrap();
        let named: Vec<_> = summary
            .not_joined
            .iter()
            .map(|it| (it.path.clone(), it.kind))
            .collect();
        let again = import_folders(ws, src, CullFlag::Neutral);
        assert_eq!(again.not_joined, [], "told once");
        named
    };

    // The copy is in the library.
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(src.path(), &[("b/1.jpg", b"jpeg")]);
    import_folders(&mut ws, src.path(), CullFlag::Neutral);
    write_files(src.path(), &[("a/1.jpg", b"jpeg"), ("a/1.arw", b"the raw")]);
    let named = parted(&mut ws, src.path(), &|| {});
    assert_eq!(named, [(src.path().join("a/1.arw"), JoinKind::Album)]);

    // It is in the trash, where the user put it.
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    fs::rename(src.path().join("a"), lib_dir.path().join("away")).unwrap();
    import_folders(&mut ws, src.path(), CullFlag::Neutral);
    let held = ws.asset_ids()[0];
    ws.soft_delete(&held, 30).unwrap();
    fs::rename(lib_dir.path().join("away"), src.path().join("a")).unwrap();
    assert_eq!(parted(&mut ws, src.path(), &|| {}), []);

    // Two pairs have one JPEG.
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(
        src.path(),
        &[
            ("a/1.jpg", b"jpeg"),
            ("a/1.arw", b"the raw"),
            ("b/1.jpg", b"jpeg"),
            ("b/1.arw", b"another raw"),
        ],
    );
    plan_in_order(src.path(), &["a", "b"]);
    let named = parted(&mut ws, src.path(), &|| {});
    assert_eq!(named, [(src.path().join("b/1.arw"), JoinKind::Album)]);

    // The files of a pair both came from other folders, into two albums, so nothing of it is new.
    let src = TempDir::new().unwrap();
    let lib_dir = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    write_files(
        src.path(),
        &[
            ("a/1.jpg", b"jpeg"),
            ("a/1.arw", b"the raw"),
            ("b/1.heic", b"heic"),
            ("b/1.arw", b"another raw"),
            ("c/1.jpg", b"jpeg"),
            ("c/1.arw", b"another raw"),
        ],
    );
    plan_in_order(src.path(), &["a", "b", "c"]);
    let named = parted(&mut ws, src.path(), &|| {});
    assert_eq!(named, [(src.path().join("c/1.arw"), JoinKind::Album)]);
}

/// The order of the run with folders as albums does not depend on that of the scan, and without them it
/// is that of the dates alone.
#[test]
fn a_group_comes_before_what_may_be_a_copy_of_its_files_in_any_scan_order() {
    let src = TempDir::new().unwrap();
    // `3` has three files, `2a` and `2b` have two, and an empty RAW makes no pair.
    let files: [(&str, &[u8]); 12] = [
        ("alone/x.jpg", b"jpeg"),
        ("alone/y.jpg", b"of no other size"),
        ("empty/x.jpg", b"jpeg"),
        ("empty/x.arw", b""),
        ("2a/x.jpg", b"jpeg"),
        ("2a/x.arw", b"raw"),
        ("2b/x.jpg", b"jpeg"),
        ("2b/x.arw", b"raw"),
        ("3/x.jpg", b"jpeg"),
        ("3/x.arw", b"raw"),
        ("3/x.heic", b"heic."),
        ("3/other.jpg", b"jpeg"),
    ];
    write_files(src.path(), &files);
    plan_in_order(src.path(), &["alone", "empty", "2a", "2b", "3"]);
    let sources = [src.path().to_path_buf()];
    let ws_dir = TempDir::new().unwrap();
    let ws = signed_workspace(ws_dir.path());
    let mut scanned = scan(&sources).unwrap();
    let order_of = |scanned: &capsule_core::import::scan::ScanResult, folders| {
        let config = ImportConfig {
            folders,
            ..ImportConfig::default()
        };
        let planned = plan(scanned, ws.db(), &config).unwrap();
        let names = planned.actions.iter().map(|(candidate, _)| {
            let path = candidate.primary_path().strip_prefix(src.path()).unwrap();
            path.to_string_lossy().into_owned()
        });
        names.collect::<Vec<_>>()
    };
    for _ in 0..scanned.candidates.len() {
        scanned.candidates.rotate_left(1);
        for _ in 0..2 {
            scanned.candidates.reverse();
            let folders = Some(folders_of(&ws, src.path()));
            assert_eq!(
                order_of(&scanned, folders),
                [
                    "alone/y.jpg",
                    "3/x.jpg",
                    "2a/x.jpg",
                    "2b/x.jpg",
                    "alone/x.jpg",
                    "empty/x.jpg",
                    "3/other.jpg",
                ]
            );
            assert_eq!(
                order_of(&scanned, None),
                [
                    "alone/x.jpg",
                    "alone/y.jpg",
                    "empty/x.jpg",
                    "2a/x.jpg",
                    "2b/x.jpg",
                    "3/other.jpg",
                    "3/x.jpg",
                ]
            );
        }
    }
}
