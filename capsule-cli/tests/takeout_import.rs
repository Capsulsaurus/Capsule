//! The acceptance for `capsule import --provider takeout`: the [Google Photos
//! migration guide]'s import + verification checklist, run against a **synthesized** Takeout
//! archive by spawning the real binary.
//!
//! Every step spawns `CARGO_BIN_EXE_capsule` (the pattern `import_round_trip.rs` and
//! `cull_round_trip.rs` established, and for the same reason: only a process boundary proves a
//! library reopened from disk carries what the import wrote). The scratch `HOME`/`XDG_*` keep
//! every spawn out of the developer's own directories.
//!
//! ## What a synthesized archive can and cannot prove
//!
//! The acceptance criterion is the guide's checklist on a **real** export. This file covers the half
//! that is a property of the *format*, which a hand-built tree reproduces exactly:
//!
//! - **Step 2 (every part extracted).** The archive is built as **two parts**, with `split.jpg`
//!   in part 1 and its JSON sidecar in part 2 — imported by naming both parts in one run.
//! - **Step 3 (the import itself)** and its reported counts.
//! - **The quirks table**: a truncated sidecar name, a `(1)` duplicate whose counter sits after
//!   the extension, an edited/original pair collapsing into one stacked candidate, and per-album
//!   `metadata.json` manifests.
//! - **The precedence rule**: a file whose own EXIF disagrees with its JSON sidecar (EXIF wins
//!   time + GPS), and a file with no EXIF at all (the exporter fills both).
//! - **"Counts" (the idempotent re-run).** Re-running the identical command reports `Nothing to
//!   import` and adds no assets — the determinism/resume half of the criterion.
//!
//! What it cannot prove is anything that depends on a real export's *content*: the magnitude
//! sanity-check against Google's own item count, the spot-hash sample of originals a user
//! retained, real camera EXIF across the long tail of phone/camera makes, real HEIC/MP4/Live
//! Photo payloads, non-ASCII and emoji filenames as Google actually encodes them, and the
//! scale-dependent behaviour of a multi-gigabyte export. Those stay for the real-archive run.
//!
//! ## Test list (the contract this file implements)
//!
//! - `a_takeout_export_imports_through_the_cli_with_its_exporter_metadata` — one run over both
//!   parts: reported counts, then every mapping-table row read back off the signed sidecars,
//!   including the split-part pairing and the two quirk-paired files.
//! - `re_running_the_same_takeout_import_skips_completed_work` — the guide's re-run step.
//! - `without_the_provider_flag_the_exporter_metadata_is_not_applied` — the flag is what turns
//!   the adapter on: the same tree imported as a plain directory keeps the bytes and loses the
//!   exporter's record, which is what makes `--provider` observable rather than cosmetic.
//! - `the_guides_metadata_sampling_step_is_executable_with_show` — the guide's
//!   sampling step, run as written, over the hash a user computed on the source file.
//!
//! - `a_takeout_export_imports_from_its_zip_parts_without_extraction` — the parts as downloaded
//!   give the same assets as the extracted tree.
//!
//! [Google Photos migration guide]: ../../capsule-docs/src/content/docs/guides/google-photos-migration.md

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::GpsSource;
use capsule_library::lifecycle::Workspace;
use jiff::Timestamp;
use uuid::Uuid;

const PASSPHRASE: &str = "takeout-import-passphrase";

/// Fast Argon2id for the fixture account. The spawned processes still run the *recorded*
/// parameters read back out of the wrapped blob, exactly as `import_round_trip.rs` explains.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// The exporter's `photoTakenTime` for `beach.jpg`, which its own EXIF must beat.
const BEACH_EXPORTER_TAKEN: i64 = 1_000_000_000;
/// The exporter's `photoTakenTime` for `plain.jpg`, which nothing in the bytes contests.
const PLAIN_EXPORTER_TAKEN: i64 = 1_609_502_400;
/// `beach.jpg`'s embedded `DateTimeOriginal`, at the offset the zone at its fix has.
const BEACH_EXIF_CIVIL: &str = "2019-03-04T05:06:07+01:00";

// ── Scratch plumbing ─────────────────────────────────────────────────────────

/// A temp directory that removes itself, so the test needs no `tempfile` dev-dependency.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-scratch-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run the real binary once, with the CLI's config/data/cache directories redirected into the
/// scratch home so no spawn touches the developer's own.
fn spawn(home: &Path, args: &[&str]) -> Output {
    spawn_in(home, home, args)
}

/// The same, run in `folder`.
fn spawn_in(folder: &Path, home: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .current_dir(folder)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn capsule");
    child
        .stdin
        .as_mut()
        .expect("stdin piped")
        .write_all(format!("{PASSPHRASE}\n").as_bytes())
        .expect("write passphrase");
    child.wait_with_output().expect("wait for capsule")
}

/// The stdout of one successful `capsule` run.
fn capsule(home: &Path, args: &[&str]) -> String {
    let out = spawn(home, args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "capsule {args:?} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// `&str` view of a path built from `temp_dir()` + a nanoid, so it is always UTF-8.
fn path(p: &Path) -> &str {
    p.to_str().expect("scratch paths are UTF-8")
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("fixture directory");
    }
    std::fs::write(path, bytes).expect("fixture file");
}

// ── The synthesized archive ──────────────────────────────────────────────────

/// One 12-byte IFD entry.
fn ifd_entry(out: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: [u8; 4]) {
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&value);
}

/// A JPEG carrying nothing but a valid EXIF APP1 segment: `DateTimeOriginal` and a GPS fix at
/// whole degrees north/east. Synthesized rather than committed — the archive under test is built
/// by the test, so there is no binary fixture to keep in step with it. (The same construction
/// `capsule-core`'s `import::enrichment::archive_tests` uses; the CLI links `capsule-core`
/// without the `media` feature, so nothing here decodes pixels and the assertions below land on
/// values that can only have come from parsing this segment.)
fn jpeg_with_exif(date: &[u8; 20], lat_deg: u32, lon_deg: u32) -> Vec<u8> {
    // Every offset below is relative to the start of the TIFF header.
    let ifd0 = 8u32;
    let sub_ifd = ifd0 + 2 + 12 * 2 + 4;
    let gps_ifd = sub_ifd + 2 + 12 + 4; // the SubIFD holds one entry
    let values = gps_ifd + 2 + 12 * 4 + 4;
    let (ascii, lat_at, lon_at) = (values, values + 20, values + 44);

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM"); // big-endian
    tiff.extend_from_slice(&0x002Au16.to_be_bytes());
    tiff.extend_from_slice(&ifd0.to_be_bytes());

    // IFD0: the Exif-SubIFD and GPS-IFD pointers.
    tiff.extend_from_slice(&2u16.to_be_bytes());
    ifd_entry(&mut tiff, 0x8769, 4, 1, sub_ifd.to_be_bytes());
    ifd_entry(&mut tiff, 0x8825, 4, 1, gps_ifd.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // Exif SubIFD: DateTimeOriginal only.
    tiff.extend_from_slice(&1u16.to_be_bytes());
    ifd_entry(&mut tiff, 0x9003, 2, 20, ascii.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // GPS IFD: refs inline, coordinates out of line.
    tiff.extend_from_slice(&4u16.to_be_bytes());
    ifd_entry(&mut tiff, 0x0001, 2, 2, *b"N\0\0\0");
    ifd_entry(&mut tiff, 0x0002, 5, 3, lat_at.to_be_bytes());
    ifd_entry(&mut tiff, 0x0003, 2, 2, *b"E\0\0\0");
    ifd_entry(&mut tiff, 0x0004, 5, 3, lon_at.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // Value area, in the order the offsets above name.
    tiff.extend_from_slice(date);
    for deg in [lat_deg, lon_deg] {
        for numerator in [deg, 0, 0] {
            tiff.extend_from_slice(&numerator.to_be_bytes());
            tiff.extend_from_slice(&1u32.to_be_bytes());
        }
    }

    let mut app1 = Vec::from(*b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut jpeg = vec![0xFF, 0xD8]; // SOI
    jpeg.extend_from_slice(&[0xFF, 0xE1]);
    let len = u16::try_from(app1.len() + 2).expect("fixture segment fits in a u16");
    jpeg.extend_from_slice(&len.to_be_bytes());
    jpeg.extend_from_slice(&app1);
    jpeg.extend_from_slice(&[0xFF, 0xD9]); // EOI
    jpeg
}

/// The media bytes of every file in the archive, keyed by the short name the assertions use.
/// Each file's bytes are distinct, so nothing is deduplicated by accident and every imported
/// asset is identifiable by its plaintext alone.
struct Media {
    beach: Vec<u8>,
    beach_dup: Vec<u8>,
    plain: Vec<u8>,
    sunset: Vec<u8>,
    sunset_edited: Vec<u8>,
    truncated: Vec<u8>,
    split: Vec<u8>,
}

/// Build a two-part Takeout export under `root`, exercising every quirk the adapter claims to
/// reconcile. Returns the media bytes so each imported asset can be identified.
///
/// Part 1 holds the tree; part 2 holds exactly one thing — `split.jpg`'s JSON sidecar, whose
/// media file lives in part 1. That is the split-archive case the guide's Step 2 insists on.
fn build_archive(root: &Path) -> Media {
    let p1 = root.join("part-001/Takeout/Google Photos");
    let p2 = root.join("part-002/Takeout/Google Photos");
    let album = p1.join("Vacation");
    let year = p1.join("Photos from 2021");

    // ── An album folder with its manifest ──────────────────────────────────
    write(
        &album.join("metadata.json"),
        br#"{"title":"Vacation 2021"}"#,
    );

    // The contested file: its own EXIF says 2019-03-04T05:06:07 at 10°N 20°E, its sidecar says
    // 2001-09-09 at 40°N 70°W — and carries the three exporter-authoritative constructs.
    let beach = jpeg_with_exif(b"2019:03:04 05:06:07\0", 10, 20);
    write(&album.join("beach.jpg"), &beach);
    write(
        &album.join("beach.jpg.json"),
        br#"{"title":"beach.jpg","description":"On the beach","photoTakenTime":{"timestamp":"1000000000"},"geoData":{"latitude":40.0,"longitude":-70.0},"favorited":true}"#,
    );

    // ── Quirk: a `(1)` duplicate, whose sidecar keeps the counter after the extension ──
    let beach_dup = b"a second file that google renamed beach(1).jpg".to_vec();
    write(&album.join("beach(1).jpg"), &beach_dup);
    write(
        &album.join("beach.jpg(1).json"),
        br#"{"title":"beach.jpg","description":"Second copy","photoTakenTime":{"timestamp":"1000000500"},"favorited":false}"#,
    );

    // ── A year bucket (never an album) holding bytes with no EXIF at all ──
    let plain = b"plain-bytes-with-no-exif".to_vec();
    write(&year.join("plain.jpg"), &plain);
    write(
        &year.join("plain.jpg.supplemental-metadata.json"),
        br#"{"title":"plain.jpg","description":"Snowy morning","photoTakenTime":{"timestamp":"1609502400"},"geoData":{"latitude":21.3,"longitude":-157.8},"favorited":false}"#,
    );

    // ── Quirk: an edited/original pair, which collapses into one stacked candidate ──
    let sunset = b"the original sunset frame".to_vec();
    let sunset_edited = b"google's edited rendition of the sunset frame".to_vec();
    write(&year.join("sunset.jpg"), &sunset);
    write(&year.join("sunset-edited.jpg"), &sunset_edited);
    write(
        &year.join("sunset.jpg.json"),
        br#"{"title":"sunset.jpg","description":"Golden hour","photoTakenTime":{"timestamp":"1620000000"},"favorited":false}"#,
    );

    // ── Quirk: a truncated sidecar name, with no `title` to fall back on, so only the
    //    shared-prefix rule can pair the two. ──
    let truncated = b"bytes of a file whose sidecar name google truncated".to_vec();
    write(
        &year.join("very-long-holiday-photo-name-002.jpg"),
        &truncated,
    );
    write(
        &year.join("very-long-holiday-photo-name-0.json"),
        br#"{"title":"very-long-holiday-photo-name-002.jpg","description":"Truncated sidecar","photoTakenTime":{"timestamp":"1630000000"},"favorited":false}"#,
    );

    // ── Quirk: the media file and its sidecar in *different* export parts ──
    let split = b"bytes whose json sidecar landed in another part".to_vec();
    write(&year.join("split.jpg"), &split);
    write(
        &p2.join("Photos from 2021/split.jpg.json"),
        br#"{"title":"split.jpg","description":"Reunited across parts","photoTakenTime":{"timestamp":"1234567890"},"favorited":true}"#,
    );

    Media {
        beach,
        beach_dup,
        plain,
        sunset,
        sunset_edited,
        truncated,
        split,
    }
}

// ── The fixture ──────────────────────────────────────────────────────────────

/// A scratch home, a two-part export, and a lazily-initialized library per test.
struct Fixture {
    _scratch: ScratchDir,
    home: PathBuf,
    parts: [PathBuf; 2],
    media: Media,
    next_library: std::cell::Cell<u32>,
}

impl Fixture {
    /// A fresh library created by a real `capsule library init`, with the fast-cost account
    /// seeded in-process before any spawn needs it (see `import_round_trip.rs` for why).
    fn library(&self) -> PathBuf {
        let n = self.next_library.get();
        self.next_library.set(n + 1);
        let library = self._scratch.path().join(format!("library-{n}"));
        let out = capsule(
            &self.home,
            &["library", "init", path(&library), "--name", "Takeout"],
        );
        assert!(out.contains("Library created at"), "stdout:\n{out}");
        drop(Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("seed the account"));
        library
    }

    /// `capsule import <part-1> <part-2> (--provider takeout | --as-files) --library <library>`.
    fn import(&self, library: &Path, provider: bool) -> String {
        let mut args = vec!["import", path(&self.parts[0]), path(&self.parts[1])];
        if provider {
            args.extend_from_slice(&["--provider", "takeout"]);
        } else {
            args.push("--as-files");
        }
        args.extend_from_slice(&["--library", path(library), "--passphrase-stdin"]);
        let out = spawn(&self.home, &args);
        let said = [out.stderr, out.stdout].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(out.status.success(), "capsule {args:?} failed:\n{said}");
        said
    }
}

fn fixture() -> Fixture {
    let scratch = ScratchDir::new();
    let home = scratch.path().join("home");
    let source = scratch.path().join("takeout-extracted");
    std::fs::create_dir_all(&home).expect("create scratch home");
    let media = build_archive(&source);
    Fixture {
        parts: [source.join("part-001"), source.join("part-002")],
        _scratch: scratch,
        home,
        media,
        next_library: std::cell::Cell::new(0),
    }
}

// ── Reading the library back ─────────────────────────────────────────────────

/// The library reopened from disk in this process, after every spawned `capsule` has exited.
fn reopen(library: &Path) -> Workspace {
    Workspace::open(library, PASSPHRASE.as_bytes(), FAST_KDF).expect("reopen the library")
}

/// The asset holding exactly these plaintext bytes.
fn asset_for(ws: &Workspace, bytes: &[u8]) -> Uuid {
    ws.asset_ids()
        .into_iter()
        .find(|id| ws.read_plaintext(id).is_ok_and(|p| p == bytes))
        .expect("an imported asset holding these bytes")
}

/// `(caption, rating, tags)` — the three exporter-authoritative registers of one asset.
fn authored(ws: &Workspace, bytes: &[u8]) -> (Option<String>, Option<u8>, Vec<String>) {
    let sidecar = &ws.asset(&asset_for(ws, bytes)).expect("asset").sidecar;
    let mut tags: Vec<String> = sidecar.tags_user.value().into_iter().collect();
    tags.sort();
    (
        sidecar.caption.get().cloned(),
        sidecar.rating.get().copied(),
        tags,
    )
}

fn capture_secs(ws: &Workspace, bytes: &[u8]) -> i64 {
    ws.asset(&asset_for(ws, bytes))
        .expect("asset")
        .sidecar
        .capture_timestamp
        .parse::<CaptureTime>()
        .expect("capture time")
        .order()
        .as_second()
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// **The guide's Step 2 + Step 3 + mapping table, in one run.** Both extracted parts are named
/// on one command line; every quirk pairs; every exporter-authoritative field lands inside the
/// signed sidecar; and the precedence rule holds in both directions.
#[test]
fn a_takeout_export_imports_through_the_cli_with_its_exporter_metadata() {
    let fx = fixture();
    let library = fx.library();

    let out = fx.import(&library, true);
    // Six candidates over seven files: the edited/original pair is *one* candidate.
    assert!(
        out.contains("Found 6 candidate(s) (7 file(s) total)."),
        "the adapter must collapse the edited pair and pair every sidecar\nsaid:\n{out}"
    );
    assert!(
        out.contains("Done:\n  7 files were imported\n"),
        "stdout:\n{out}"
    );

    let ws = reopen(&library);
    assert_eq!(ws.asset_ids().len(), 7, "one asset per media file");

    // ── Row: EXIF beats the exporter for capture time and GPS ──────────────
    let beach = asset_for(&ws, &fx.media.beach);
    let beach_sidecar = &ws.asset(&beach).expect("asset").sidecar;
    let exif_instant = BEACH_EXIF_CIVIL
        .parse::<Timestamp>()
        .expect("the fixture's EXIF instant");
    assert_eq!(
        capture_secs(&ws, &fx.media.beach),
        exif_instant.as_second(),
        "the file's own EXIF capture time must win over the exporter's"
    );
    assert_ne!(capture_secs(&ws, &fx.media.beach), BEACH_EXPORTER_TAKEN);
    let gps = beach_sidecar
        .gps
        .as_ref()
        .expect("a fix reached the sidecar");
    assert_eq!((gps.lat, gps.lon), (10.0, 20.0), "the embedded fix wins");
    assert_eq!(gps.source, GpsSource::Exif);

    // ── Rows: the three exporter-authoritative constructs, plus album membership ──
    assert_eq!(
        authored(&ws, &fx.media.beach),
        (
            Some("On the beach".to_string()),
            Some(5),
            vec!["Vacation 2021".to_string()]
        ),
        "caption, favorite→rating, and the album title as a user tag"
    );

    // Enrichment is written *inside* the signed sidecar, so the asset must still verify.
    assert_eq!(ws.verify(&beach).expect("verify"), VerifyOutcome::Accept);

    // ── Row: the exporter fills capture + GPS when the bytes carry neither ──
    assert_eq!(capture_secs(&ws, &fx.media.plain), PLAIN_EXPORTER_TAKEN);
    let plain_sidecar = &ws
        .asset(&asset_for(&ws, &fx.media.plain))
        .expect("asset")
        .sidecar;
    let plain_gps = plain_sidecar.gps.as_ref().expect("the exporter's fix");
    assert_eq!((plain_gps.lat, plain_gps.lon), (21.3, -157.8));
    assert_eq!(
        plain_gps.source,
        GpsSource::Manual,
        "a fix read from the exporter's record must not claim to be this file's EXIF"
    );
    assert_eq!(
        authored(&ws, &fx.media.plain),
        (Some("Snowy morning".to_string()), None, Vec::new()),
        "a year bucket is not an album, and an unstarred photo writes no rating"
    );

    // ── Quirk: the `(1)` duplicate is its own asset with its own sidecar ──
    assert_eq!(
        authored(&ws, &fx.media.beach_dup),
        (
            Some("Second copy".to_string()),
            None,
            vec!["Vacation 2021".to_string()]
        ),
        "the duplicate must pair with `beach.jpg(1).json`, not with `beach.jpg.json`"
    );

    // ── Quirk: the truncated sidecar pairs on its title ──
    assert_eq!(
        authored(&ws, &fx.media.truncated).0,
        Some("Truncated sidecar".to_string())
    );

    // ── Quirk: the sidecar that landed in the other export part ──
    assert_eq!(
        authored(&ws, &fx.media.split),
        (
            Some("Reunited across parts".to_string()),
            Some(5),
            Vec::new()
        ),
        "naming both parts in one run must reunite the media file with its sidecar"
    );

    // ── Quirk: the edited rendition is stacked onto its original, not orphaned ──
    let original = ws
        .asset(&asset_for(&ws, &fx.media.sunset))
        .expect("asset")
        .sidecar
        .stack_membership
        .get()
        .cloned()
        .flatten()
        .expect("the original is a stack member");
    let edited = ws
        .asset(&asset_for(&ws, &fx.media.sunset_edited))
        .expect("asset")
        .sidecar
        .stack_membership
        .get()
        .cloned()
        .flatten()
        .expect("the edited rendition is a stack member");
    assert_eq!(
        original.stack_id, edited.stack_id,
        "an edited/original pair must land as one stack"
    );
    // Both renditions inherit the photograph's exporter record.
    assert_eq!(
        authored(&ws, &fx.media.sunset_edited).0,
        Some("Golden hour".to_string())
    );
}

/// **The guide's "Counts" checklist step.** Re-running the identical command imports nothing and
/// adds no assets — the determinism/resume half of the acceptance criterion, which a synthesized
/// archive proves as well as a real one does.
#[test]
fn re_running_the_same_takeout_import_skips_completed_work() {
    let fx = fixture();
    let library = fx.library();

    let first = fx.import(&library, true);
    assert!(
        first.contains("Done:\n  7 files were imported\n"),
        "stdout:\n{first}"
    );
    let after_first = reopen(&library).asset_ids().len();
    assert_eq!(after_first, 7);

    let second = fx.import(&library, true);
    assert!(
        second.contains("Nothing to import."),
        "the guide's re-run step must report nothing to do\nstdout:\n{second}"
    );
    assert_eq!(
        reopen(&library).asset_ids().len(),
        after_first,
        "a re-run must add no assets"
    );
}

/// **What `--provider` is for.** The same tree imported as a plain directory brings the bytes
/// across and nothing else: no album tag, no favorite, no caption, and a capture time that is
/// the import clock rather than the exporter's `photoTakenTime`. This is the state the migration
/// guide described before this change.
#[test]
fn as_ordinary_files_the_exporter_metadata_is_not_applied() {
    let fx = fixture();
    let library = fx.library();

    fx.import(&library, false);
    let ws = reopen(&library);

    for bytes in [&fx.media.beach, &fx.media.plain, &fx.media.split] {
        assert_eq!(
            authored(&ws, bytes),
            (None, None, Vec::new()),
            "a plain filesystem import must write no exporter metadata at all"
        );
    }
    assert_ne!(
        capture_secs(&ws, &fx.media.plain),
        PLAIN_EXPORTER_TAKEN,
        "a file whose time lived only in the Takeout JSON gets the import clock instead"
    );
    // The bytes themselves still come across, EXIF and all — that never depended on the flag.
    let beach = ws.asset(&asset_for(&ws, &fx.media.beach)).expect("asset");
    assert_eq!(
        beach.sidecar.gps.as_ref().map(|g| g.source),
        Some(GpsSource::Exif)
    );
}

/// A `--provider` run says which adapter read the source, alongside the phase lines every
/// import prints; a plain import does not.
#[test]
fn a_provider_import_announces_its_adapter_and_a_plain_one_does_not() {
    let fx = fixture();
    let library = fx.library();

    let out = fx.import(&library, true);

    let notice = "Reading the source as a Google Takeout export.";
    assert!(out.contains(notice), "stdout:\n{out}");

    for line in ["Scanning source files…", "Importing…"] {
        assert!(out.contains(line), "{line:?} missing from:\n{out}");
    }

    // A plain filesystem import takes the other arm, so it must NOT claim a provider.
    let plain_library = fx.library();
    let plain = fx.import(&plain_library, false);
    assert!(
        !plain.contains(notice),
        "a plain import must not announce an export adapter\nstdout:\n{plain}"
    );
}

/// `capsule import <args> --library <library>`, and what it says on stderr.
fn import_with(home: &Path, library: &Path, args: &[&str]) -> (Option<i32>, String) {
    let mut all = vec!["import"];
    all.extend_from_slice(args);
    all.extend_from_slice(&["--library", path(library), "--passphrase-stdin"]);
    let out = spawn(home, &all);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), said)
}

/// Pipeline S12: nothing is imported from an export that nobody said how to read, whatever else is asked
/// for, and the message names its folders.
#[test]
fn an_export_is_refused_as_ordinary_files_before_the_first_file() {
    let fx = fixture();
    let library = fx.library();
    let parts = [path(&fx.parts[0]), path(&fx.parts[1])];
    for more in [
        &[][..],
        &["--dry-run"],
        &["--relocate"],
        &["--relocate", "--dry-run"],
        &["--json"],
        &["--stream"],
    ] {
        let (code, said) = import_with(&fx.home, &library, &[&parts[..], more].concat());
        assert_eq!(code, Some(2), "{more:?}: {said}");
        for part in &fx.parts {
            let folder = part.join("Takeout");
            assert!(said.contains(path(&folder)), "{more:?}: {said}");
        }
        assert!(said.contains("--provider takeout"), "{more:?}: {said}");
        assert!(said.contains("--as-files"), "{more:?}: {said}");
    }
    assert!(reopen(&library).asset_ids().is_empty());
    assert!(
        fx.parts[0]
            .join("Takeout/Google Photos/Photos from 2021/plain.jpg")
            .exists()
    );
    let both = ["--as-files", "--provider", "takeout"];
    let (code, _) = import_with(&fx.home, &library, &[&parts[..], &both].concat());
    assert_eq!(code, Some(2));
}

/// A drive with photos of its own, one of which is in the export deep inside it as well.
fn drive(fx: &Fixture) -> (PathBuf, PathBuf) {
    let drive = fx._scratch.path().join("drive");
    let export = drive.join("old/backup/Takeout");
    std::fs::create_dir_all(export.parent().expect("a parent")).expect("a folder");
    std::fs::rename(fx.parts[0].join("Takeout"), &export).expect("move the export");
    write(&drive.join("2019/own.jpg"), b"a photo of the drive alone");
    write(&drive.join("2021/copy.jpg"), &fx.media.plain);
    write(&drive.join("2021/beach.jpg"), &fx.media.beach);
    (drive, export)
}

/// Pipeline S12, by the two commands that the message gives.
#[test]
fn a_drive_with_an_export_deep_inside_is_imported_in_two_runs() {
    let fx = fixture();
    let library = fx.library();
    let (drive, export) = drive(&fx);
    let (code, said) = import_with(&fx.home, &library, &[path(&drive), "--relocate"]);
    assert_eq!(code, Some(2), "{said}");
    let left_out = format!("{}/", path(&export));
    assert!(
        said.contains(&format!(
            "capsule import '{}' --provider takeout",
            path(&export)
        )),
        "{said}"
    );
    assert!(said.contains(&format!("--exclude '{left_out}'")), "{said}");

    let first = [path(&export), "--provider", "takeout"];
    let (code, said) = import_with(&fx.home, &library, &first);
    assert_eq!(code, Some(0), "{said}");
    let then = [path(&drive), "--relocate", "--exclude", &left_out];
    let (code, said) = import_with(&fx.home, &library, &then);
    assert_eq!(code, Some(0), "{said}");

    let ws = reopen(&library);
    asset_for(&ws, b"a photo of the drive alone");
    assert_eq!(capture_secs(&ws, &fx.media.plain), PLAIN_EXPORTER_TAKEN);
    // The album too, of a photo that the second run met again.
    let (caption, _, tags) = authored(&ws, &fx.media.beach);
    assert_eq!(
        (caption.as_deref(), tags),
        (Some("On the beach"), vec!["Vacation 2021".to_owned()])
    );
    // Relocated, left where it is as a duplicate, and copied.
    assert!(!drive.join("2019/own.jpg").exists());
    assert!(drive.join("2021/copy.jpg").exists());
    assert!(
        export
            .join("Google Photos/Photos from 2021/plain.jpg")
            .exists()
    );
}

/// Pipeline S12: what hid a record from the look for one. Each is refused, and none gives a command that a
/// shell or the user would take wrongly.
#[test]
fn a_record_is_found_however_it_is_given() {
    let fx = fixture();
    let library = fx.library();
    let trip = fx._scratch.path().join("Trip");
    let (photo, record) = (trip.join("a.jpg"), trip.join("a.jpg.json"));
    write(&photo, b"a photo");
    let text = r#"{"title":"a.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#;
    let long = text.replace("a.jpg", &"x".repeat(100_000));
    let units: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let marked = |mark: &[u8], text: &[u8]| [mark, text].concat();
    let folder = [path(&trip)];
    let mut missed = Vec::new();
    for (what, held, args) in [
        ("named alone", text.into(), &[path(&photo)][..]),
        ("left out", text.into(), &[folder[0], "--exclude", "*.json"]),
        (
            "with a mark",
            marked(b"\xEF\xBB\xBF", text.as_bytes()),
            &folder,
        ),
        ("in UTF-16", marked(b"\xFF\xFE", &units), &folder),
        ("long", long.into_bytes(), &folder),
    ] {
        write(&record, &held);
        let (code, said) = import_with(&fx.home, &library, &[args, &["--dry-run"]].concat());
        if code != Some(2) || said.contains('<') || !said.contains(path(&library)) {
            missed.push(what);
        }
    }
    assert_eq!(missed, [] as [&str; 0]);
}

/// Pipeline S12: `cd Trip`, then `capsule import *.jpg`. The command the message gives works from any folder.
#[test]
fn photos_that_are_given_by_bare_names_are_named_by_their_real_folder() {
    let fx = fixture();
    let library = fx.library();
    let trip = fx._scratch.path().join("Trip");
    let text = r#"{"title":"a.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#;
    for name in ["a.jpg", "b.jpg"] {
        write(&trip.join(name), name.as_bytes());
        write(&trip.join(format!("{name}.json")), text.as_bytes());
    }
    let args = [
        "import",
        "a.jpg",
        "b.jpg",
        "--library",
        path(&library),
        "--passphrase-stdin",
    ];
    let out = spawn_in(&trip, &fx.home, &args);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{said}");
    let command = format!("capsule import '{}' --provider takeout", path(&trip));
    assert!(said.contains(&format!("\n  {}\n", path(&trip))), "{said}");
    assert!(said.contains(&command), "{said}");
    // Both photos are in it, so there is nothing to import after it.
    assert!(!said.contains("--exclude"), "{said}");

    let (code, said) = import_with(&fx.home, &library, &[path(&trip), "--provider", "takeout"]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(capture_secs(&reopen(&library), b"b.jpg"), 1_000_000_000);
}

/// A folder beside the export whose name differs in the case alone is imported by the second run.
#[test]
fn the_exclusion_that_the_message_gives_leaves_out_the_export_alone() {
    let fx = fixture();
    let library = fx.library();
    let (drive, export) = drive(&fx);
    write(
        &drive.join("old/backup/takeout/own.jpg"),
        b"in a folder of nearly that name",
    );
    let left_out = format!("{}/", path(&export));
    let (code, said) = import_with(&fx.home, &library, &[path(&drive), "--exclude", &left_out]);
    assert_eq!(code, Some(0), "{said}");
    let ws = reopen(&library);
    let mut ids = ws.asset_ids().into_iter();
    let is_it = |id: Uuid| {
        ws.read_plaintext(&id)
            .is_ok_and(|p| p == b"in a folder of nearly that name")
    };
    assert!(ids.any(is_it), "it was left out");
}

/// Pipeline S12: a record that lies loose in a drive does not make the drive an export. Its photo and it
/// are moved into a folder of their own, and then all goes the way the messages say.
#[test]
fn a_loose_record_in_the_root_of_a_drive_is_moved_and_imported_as_an_export() {
    let fx = fixture();
    let library = fx.library();
    let (drive, export) = drive(&fx);
    let (photo, record) = (drive.join("loose.jpg"), drive.join("loose.jpg.json"));
    write(&photo, b"a loose photo");
    write(
        &record,
        br#"{"title":"loose.jpg","photoTakenTime":{"timestamp":"1000000000"}}"#,
    );

    let (code, said) = import_with(&fx.home, &library, &[path(&drive), "--relocate"]);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains(&format!("\n  {}\n", path(&record))), "{said}");
    assert!(
        said.contains(&format!("capsule import '{}' --provider", path(&export))),
        "{said}"
    );
    assert!(!said.contains(&format!("'{}'", path(&drive))), "{said}");

    let own = drive.join("loose of Google");
    std::fs::create_dir(&own).expect("a folder");
    for file in [&photo, &record] {
        std::fs::rename(file, own.join(file.file_name().expect("a name"))).expect("move it");
    }
    let (code, said) = import_with(&fx.home, &library, &[path(&drive), "--relocate"]);
    assert_eq!(code, Some(2), "{said}");
    let (own, export) = (path(&own), path(&export));
    // In the order of the paths.
    assert!(
        said.contains(&format!("capsule import '{own}' '{export}' --provider")),
        "{said}"
    );

    let first = [own, export, "--provider", "takeout"];
    let (code, said) = import_with(&fx.home, &library, &first);
    assert_eq!(code, Some(0), "{said}");
    let (own, export) = (format!("{own}/"), format!("{export}/"));
    let then = [
        path(&drive),
        "--relocate",
        "--exclude",
        &own,
        "--exclude",
        &export,
    ];
    let (code, said) = import_with(&fx.home, &library, &then);
    assert_eq!(code, Some(0), "{said}");
    let ws = reopen(&library);
    assert_eq!(capture_secs(&ws, b"a loose photo"), 1_000_000_000);
    asset_for(&ws, b"a photo of the drive alone");
}

/// Why the message says to import the export first. The date is kept in that order alone.
#[test]
fn a_photo_in_both_keeps_what_the_first_import_said_of_it() {
    let fx = fixture();
    let library = fx.library();
    let (drive, export) = drive(&fx);
    let left_out = format!("{}/", path(&export));
    let (code, said) = import_with(&fx.home, &library, &[path(&drive), "--exclude", &left_out]);
    assert_eq!(code, Some(0), "{said}");
    let (code, said) = import_with(
        &fx.home,
        &library,
        &[path(&export), "--provider", "takeout"],
    );
    assert_eq!(code, Some(0), "{said}");
    let ws = reopen(&library);
    assert_ne!(capture_secs(&ws, &fx.media.plain), PLAIN_EXPORTER_TAKEN);
    assert_eq!(authored(&ws, &fx.media.beach), (None, None, Vec::new()));
}

/// A program that touched the records can have written them with a byte order mark, or in UTF-16.
#[test]
fn records_in_another_writing_of_the_text_keep_date_caption_and_album() {
    let fx = fixture();
    let text = |path: &Path| std::fs::read_to_string(path).expect("a record");
    let google = fx.parts[0].join("Takeout/Google Photos");
    let beach = google.join("Vacation/beach.jpg.json");
    let plain = google.join("Photos from 2021/plain.jpg.supplemental-metadata.json");
    let album = google.join("Vacation/metadata.json");
    for marked in [&beach, &album] {
        write(marked, format!("\u{FEFF}{}", text(marked)).as_bytes());
    }
    let units: Vec<u16> = text(&plain).encode_utf16().collect();
    let units = std::iter::once(0xFEFF).chain(units);
    write(
        &plain,
        &units.flat_map(u16::to_le_bytes).collect::<Vec<u8>>(),
    );

    let library = fx.library();
    let out = fx.import(&library, true);
    assert!(!out.contains("could not be read or imported"), "{out}");
    let ws = reopen(&library);
    let (caption, _, tags) = authored(&ws, &fx.media.beach);
    assert_eq!(
        (caption.as_deref(), tags),
        (Some("On the beach"), vec!["Vacation 2021".to_owned()])
    );
    assert_eq!(capture_secs(&ws, &fx.media.plain), PLAIN_EXPORTER_TAKEN);
    assert_eq!(
        authored(&ws, &fx.media.plain).0.as_deref(),
        Some("Snowy morning")
    );
}

/// The migration guide's metadata-sampling step, executed as written. The user
/// holds the source file's SHA-256 from the guide's spot-hash step; `capsule show` takes a
/// prefix of it and prints the exporter-authoritative values the import folded into the
/// signed sidecar — the caption, the favourite as five stars, the album as a user tag — and
/// the file's own EXIF fix, which beat the exporter's.
#[test]
fn the_guides_metadata_sampling_step_is_executable_with_show() {
    let fx = fixture();
    let library = fx.library();
    fx.import(&library, true);

    // `shasum -a 256 beach.jpg`, as the guide instructs, and its first eight hex digits.
    let hex = capsule_core::crypto::hash::hash_bytes(&fx.media.beach).to_hex();
    let page = capsule(
        &fx.home,
        &[
            "show",
            &hex[..8],
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );

    for expected in [
        hex.as_str(),
        "On the beach",
        "5/5",
        "Vacation 2021",
        "10.000000, 20.000000 (WGS-84, EXIF)",
        BEACH_EXIF_CIVIL,
    ] {
        assert!(page.contains(expected), "missing {expected:?} in:\n{page}");
    }

    // The exporter-filled fix is labelled as such, so a user can tell it apart from EXIF.
    let plain_hex = capsule_core::crypto::hash::hash_bytes(&fx.media.plain).to_hex();
    let plain = capsule(
        &fx.home,
        &[
            "show",
            &plain_hex[..8],
            "--library",
            path(&library),
            "--passphrase-stdin",
        ],
    );
    assert!(
        plain.contains("21.300000, -157.800000 (WGS-84, manual)"),
        "{plain}"
    );
    assert!(plain.contains("Snowy morning"), "{plain}");
    assert!(
        plain.contains("Rating:          (not set)"),
        "an unstarred photo's rating is spelled out:\n{plain}"
    );
}

/// **Nothing is skipped quietly** (pipeline S1). A sidecar that pairs with no file, and one that
/// is not JSON, are both named by `--json`; the photo beside the torn one still imports. A re-run,
/// which has nothing to import, names them again.
#[test]
fn a_sidecar_that_reaches_no_photo_is_named_in_the_json_report() {
    let fx = fixture();
    let library = fx.library();
    let year = fx.parts[0].join("Takeout/Google Photos/Photos from 2021");
    let orphan = year.join("renamed-away.jpg.json");
    write(
        &orphan,
        br#"{"title":"renamed-away.jpg","description":"x"}"#,
    );
    let torn = year.join("torn.jpg.json");
    write(&torn, b"{\"title\":");
    write(&year.join("torn.jpg"), b"the photo beside a torn sidecar");

    let run = || -> serde_json::Value {
        let out = spawn(
            &fx.home,
            &[
                "import",
                path(&fx.parts[0]),
                path(&fx.parts[1]),
                "--provider",
                "takeout",
                "--library",
                path(&library),
                "--passphrase-stdin",
                "--json",
            ],
        );
        // The rest was imported, and a script is told that one file was not.
        assert_eq!(out.status.code(), Some(8));
        serde_json::from_slice(&out.stdout).expect("one JSON document")
    };
    for (pass, imported) in [("first", 8), ("second", 0)] {
        let report = run();
        assert_eq!(report["imported"], imported, "{pass}: {report:#}");
        assert_eq!(report["sidecars_without_pair"], 1, "{pass}");
        assert_eq!(report["errors"], 1, "{pass}");
        let status = |p: &Path| {
            report["outcomes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["path"] == path(p))
                .unwrap_or_else(|| panic!("{pass}: {} is not reported", p.display()))["status"]
                .clone()
        };
        assert_eq!(status(&orphan), "sidecar_without_pair");
        assert_eq!(status(&torn), "failed");
    }
}

/// Pack the tree under `part` into the ZIP Google would send: deflated JSON, stored media.
fn pack(part: &Path, archive: &Path) {
    use zip::write::SimpleFileOptions;

    fn add(zip: &mut zip::ZipWriter<std::fs::File>, root: &Path, dir: &Path) {
        for entry in std::fs::read_dir(dir).expect("list the part") {
            let at = entry.expect("an entry").path();
            if at.is_dir() {
                add(zip, root, &at);
                continue;
            }
            let method = if at.extension().is_some_and(|e| e == "json") {
                zip::CompressionMethod::Deflated
            } else {
                zip::CompressionMethod::Stored
            };
            let name = at.strip_prefix(root).expect("inside the part");
            zip.start_file(
                path(name),
                SimpleFileOptions::default().compression_method(method),
            )
            .expect("start the entry");
            zip.write_all(&std::fs::read(&at).expect("read the file"))
                .expect("write the entry");
        }
    }

    std::fs::create_dir_all(archive.parent().expect("a parent")).expect("the downloads folder");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(archive).expect("create the archive"));
    add(&mut zip, part, part);
    zip.finish().expect("finish the archive");
}

/// What each imported file became, by its bytes: everything the exporter's record can change.
fn by_content(library: &Path) -> std::collections::BTreeMap<Vec<u8>, String> {
    let ws = reopen(library);
    ws.asset_ids()
        .iter()
        .map(|id| {
            let sidecar = &ws.asset(id).expect("asset").sidecar;
            let mut tags: Vec<String> = sidecar.tags_user.value().into_iter().collect();
            tags.sort();
            let gps = sidecar.gps.as_ref().map(|g| (g.lat, g.lon, g.source));
            let stack = sidecar.stack_membership.get().cloned().flatten();
            let seen = format!(
                "{} {:?} {:?} {tags:?} {gps:?} {:?} {:?}",
                sidecar.capture_timestamp,
                sidecar.caption.get(),
                sidecar.rating.get(),
                sidecar.original_filename,
                stack.map(|s| s.role),
            );
            (ws.read_plaintext(id).expect("the original reads"), seen)
        })
        .collect()
}

/// The downloaded parts import exactly as the extracted ones do, named one by one or by their
/// folder, and are left as they were. A Move is refused, because a file cannot be deleted out of
/// an archive, and so is a part that was cut short.
#[test]
fn a_takeout_export_imports_from_its_zip_parts_without_extraction() {
    let mut fx = fixture();
    let extracted = fx.library();
    fx.import(&extracted, true);

    let downloads = fx._scratch.path().join("downloads");
    let zips = [1, 2].map(|n| downloads.join(format!("takeout-20260101T000000Z-00{n}.zip")));
    for (part, zip) in fx.parts.iter().zip(&zips) {
        pack(part, zip);
    }
    let before = zips.each_ref().map(|z| std::fs::read(z).expect("read"));
    fx.parts = zips.clone();
    let named = fx.library();
    let out = fx.import(&named, true);
    assert!(
        out.contains("Done:\n  7 files were imported\n"),
        "stdout:\n{out}"
    );
    assert_eq!(by_content(&named), by_content(&extracted));

    let folder = |library: &Path, extra: &[&str]| {
        let mut args = vec![
            "import",
            path(&downloads),
            "--provider",
            "takeout",
            "--library",
            path(library),
            "--passphrase-stdin",
        ];
        args.extend_from_slice(extra);
        spawn(&fx.home, &args)
    };
    let by_folder = fx.library();
    assert!(folder(&by_folder, &[]).status.success());
    assert_eq!(by_content(&by_folder), by_content(&extracted));

    let moved = fx.library();
    let refused = folder(&moved, &["--move"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("cannot be moved, only copied"),
        "stderr:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(reopen(&moved).asset_ids().is_empty());
    assert_eq!(
        before,
        zips.each_ref().map(|z| std::fs::read(z).expect("read"))
    );

    std::fs::write(&zips[1], &before[1][..before[1].len() / 2]).expect("cut the part short");
    let cut = folder(&moved, &[]);
    assert!(!cut.status.success());
    assert!(
        String::from_utf8_lossy(&cut.stderr).contains("cannot be read as a ZIP archive"),
        "stderr:\n{}",
        String::from_utf8_lossy(&cut.stderr)
    );
    assert!(reopen(&moved).asset_ids().is_empty());
}

/// A photo that two parts hold is imported once, and `--json` names its asset for the copy too. The
/// most recently modified copy is the one imported (pipeline O2), and the path settles a tie.
#[test]
fn a_photo_that_two_parts_hold_is_reported_as_a_duplicate_of_the_first() {
    let written = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let newer = written + Duration::from_secs(1);
    for (part2_modified, kept, skipped) in [(written, "part1", "part2"), (newer, "part2", "part1")]
    {
        let fx = fixture();
        let library = fx.library();
        let source = fx.home.join("twice");
        let photo = |part: &str| source.join(part).join("Takeout/Google Photos/Trip/a.jpg");
        for (part, modified) in [("part1", written), ("part2", part2_modified)] {
            let copy = photo(part);
            write(&copy, b"one photo, downloaded twice");
            let file = std::fs::File::options().write(true).open(&copy);
            let file = file.expect("open the copy");
            file.set_modified(modified).expect("date the copy");
        }
        let out = spawn(
            &fx.home,
            &[
                "import",
                path(&source),
                "--provider",
                "takeout",
                "--library",
                path(&library),
                "--passphrase-stdin",
                "--json",
            ],
        );
        assert_eq!(out.status.code(), Some(0));
        let report: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("one JSON document");
        assert_eq!(
            (&report["imported"], &report["duplicates"]),
            (&1.into(), &1.into())
        );
        let [first, copy] = report["outcomes"].as_array().unwrap().as_slice() else {
            panic!("{report:#}");
        };
        // The outcomes are in the order of the sources, whichever copy is kept.
        let (first, copy) = if kept == "part1" {
            (first, copy)
        } else {
            (copy, first)
        };
        assert_eq!(first["path"], path(&photo(kept)), "{report:#}");
        assert_eq!(first["status"], "imported");
        assert_eq!(copy["path"], path(&photo(skipped)), "{report:#}");
        assert_eq!(copy["status"], "duplicate");
        assert!(first["asset_id"].is_string(), "{report:#}");
        assert_eq!(copy["asset_id"], first["asset_id"]);
        assert_eq!(copy["error"], serde_json::Value::Null);
    }
}
