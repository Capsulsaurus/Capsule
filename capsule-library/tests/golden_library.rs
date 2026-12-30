//! The golden libraries: what an earlier build wrote, and that this build still opens, edits,
//! rebuilds and verifies it without loss (design/versioning § Client Library Format).
//!
//! Each is `tests/golden/{name}.tar.gz`, a whole library directory, beside `{name}.json`, what the
//! build that wrote it read back from it. They use throwaway keys and generated photos. Every test
//! here runs over every one of them, on a copy.
//!
//! [`record_the_golden_library`] writes the pair named [`NEWEST`]. A pair in [`PINNED`] is
//! never recorded again: a change of a format gives [`NEWEST`] another name.
#![expect(
    clippy::unwrap_used,
    reason = "a failed step names itself by its line, and the test ends there"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::DerivativeRole;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::{EntryDatum, ImportMode};
use capsule_core::exif::raw_fixtures::cr3;
use capsule_core::media::video::fixtures::mov;
use capsule_core::sidecar::CullFlag;
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};
use capsule_library::db::DatabaseDriver;
use capsule_library::import::{
    CancellationToken, ImportConfig, ImportOutcome, ImportRecords, RecordedOutcome, RunState,
    execute, plan, scan_paths,
};
use capsule_library::library::{init_library, open_library, rebuild_index};
use capsule_library::lifecycle::time_batch::TimeCorrection;
use capsule_library::lifecycle::{Damage, FeedRecords, Workspace};
use capsule_library::sidecar_io::{read_library_version, write_library_version};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use gamut_core::{Dimensions, EncodeImage, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;
use gamut_png::PngEncoder;
use jiff::{SignedDuration, civil};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

/// The golden library [`record_the_golden_library`] writes.
const NEWEST: &str = "alpha-2";

/// The golden libraries of the pinned formats, with the SHA-256 of the archive and of what was read in
/// it (design/versioning, rules L1 and L6). Entries are added and never changed.
const PINNED: [(&str, &str, &str); 1] = [(
    "alpha-2",
    "69f9ae3c40ac8b2f3395b93b8935b00bc1a0162e856a25488f6fe805aa836317",
    "2f8574cd743667bb216724b90a4a4ea7efe10bdb706378d3cda0a8fc0ac7dde5",
)];

/// It opens nothing but the golden libraries.
const PASSPHRASE: &[u8] = b"golden library passphrase";

/// The cost of unlocking one. A library records its own, so a real one opens the same way.
const KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

// ── What a library holds ─────────────────────────────────────────────────────

/// Everything of a library that a later build must still read. A field that a later build adds
/// takes `#[serde(default)]`, so the older files still read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Contents {
    albums: BTreeMap<Uuid, String>,
    assets: BTreeMap<Uuid, Asset>,
    /// What the SQLite catalog says of each asset.
    index: BTreeMap<Uuid, IndexRow>,
    /// The purged assets, of which only the chain is left.
    purged: BTreeSet<Uuid>,
    /// The labels of each stack.
    stack_labels: BTreeMap<Uuid, BTreeSet<String>>,
    /// The assets of each batch of time corrections.
    time_batches: BTreeMap<Uuid, Vec<Uuid>>,
    /// Each import run: the files by name.
    imports: BTreeMap<Uuid, BTreeMap<String, ImportedFile>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Asset {
    file_name: Option<String>,
    sha256: String,
    album: Uuid,
    /// The epoch whose key its newest record is sealed under.
    epoch: u32,
    /// How many signed records its chain has.
    records: usize,
    /// The folder of its files, below `media/`.
    folder: String,
    captured_as_imported: String,
    captured: String,
    /// What the import read of the file: its type, size, camera, exposure, video and dates.
    facts: serde_json::Value,
    location: Option<(f64, f64)>,
    caption: Option<String>,
    rating: Option<u8>,
    tags: BTreeSet<String>,
    cull: CullFlag,
    hidden: bool,
    trashed: bool,
    stack: Option<Uuid>,
    attached_to: Option<Uuid>,
    /// The digest of the thumbnail that is stored for it.
    thumbnail: Option<String>,
    /// The digest of the preview that is stored for it.
    preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IndexRow {
    captured_local: i64,
    captured_utc: Option<i64>,
    album: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
    location: Option<(f64, f64)>,
    caption: Option<String>,
    rating: i64,
    tags: BTreeSet<String>,
    hidden: bool,
    trashed: bool,
    stack: Option<String>,
    hidden_by_stack: bool,
    attached_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ImportedFile {
    outcome: RecordedOutcome,
    asset: Option<Uuid>,
    sha256: Option<String>,
}

fn index_of(db: &DatabaseDriver) -> BTreeMap<Uuid, IndexRow> {
    let ids = db.asset_ids().unwrap();
    ids.into_iter()
        .map(|id| {
            let row = db.find_by_uuid(&id).unwrap().unwrap();
            let row = IndexRow {
                captured_local: row.capture_timestamp,
                captured_utc: row.capture_utc,
                album: row.album_id,
                width: row.width,
                height: row.height,
                duration_ms: row.duration_ms,
                location: row.latitude.zip(row.longitude),
                caption: row.caption,
                rating: row.rating,
                tags: db.tags_for(&id).unwrap().into_iter().collect(),
                hidden: row.is_hidden,
                trashed: row.is_deleted,
                stack: row.stack_id,
                hidden_by_stack: row.is_stack_hidden,
                attached_to: row.attached_to,
            };
            (id.parse().unwrap(), row)
        })
        .collect()
}

fn asset_of(ws: &Workspace, id: &Uuid) -> Asset {
    let state = ws.asset(id).unwrap();
    let sidecar = &state.sidecar;
    let original = ws.original_path(id).unwrap();
    let folder = original.parent().unwrap();
    let folder = folder.strip_prefix(ws.root().join("media")).unwrap();
    let stored = |role| {
        let stored = ws.stored_derivative(id, role).unwrap();
        stored.map(|picture| hash_bytes(&picture.bytes).to_hex())
    };
    Asset {
        file_name: sidecar.original_filename.clone(),
        sha256: sidecar.hash.to_hex(),
        album: state.album_id,
        epoch: state
            .chain
            .records()
            .last()
            .unwrap()
            .manifest
            .core
            .amk_version
            .0,
        records: state.chain.records().len(),
        folder: folder.to_str().unwrap().replace('\\', "/"),
        captured_as_imported: sidecar.capture_timestamp.clone(),
        captured: sidecar.effective_capture_timestamp().to_owned(),
        facts: json!({
            "content_type": sidecar.content_type,
            "dimensions": sidecar.dimensions,
            "camera": sidecar.camera_id,
            "capture_settings": sidecar.capture_settings,
            "video": sidecar.video,
            "source_times": sidecar.source_times,
            "capture_source": sidecar.capture_source,
        }),
        location: sidecar.effective_gps().map(|gps| (gps.lat, gps.lon)),
        caption: sidecar.caption.get().cloned(),
        rating: sidecar.rating.get().copied(),
        tags: sidecar.tags_user.value(),
        cull: ws.cull_flag(id),
        hidden: ws.is_hidden(id),
        trashed: ws.is_trashed(id),
        stack: stack_of(ws, id),
        attached_to: ws.photo_of(id),
        thumbnail: stored(DerivativeRole::Thumbnail),
        preview: stored(DerivativeRole::Preview),
    }
}

fn stack_of(ws: &Workspace, id: &Uuid) -> Option<Uuid> {
    let membership = ws.asset(id)?.sidecar.stack_membership.get()?;
    membership.as_ref().map(|stack| stack.stack_id)
}

fn contents_of(ws: &Workspace) -> Contents {
    let assets: BTreeMap<_, _> = ws
        .asset_ids()
        .into_iter()
        .map(|id| (id, asset_of(ws, &id)))
        .collect();
    let stacks: BTreeSet<Uuid> = assets.values().filter_map(|asset| asset.stack).collect();
    let records = ImportRecords::of(ws.root());
    let runs = records.run_ids().unwrap().into_iter().map(|id| {
        let run = records.run(id).unwrap();
        assert_eq!((run.state, run.damaged_lines), (RunState::Completed, 0));
        let files = run.files.into_iter().map(|file| {
            // The end of the path: the libraries were recorded on some other machine.
            let path = file.path.to_string_lossy().replace('\\', "/");
            let name = path.rsplit('/').next().unwrap().to_owned();
            let file = ImportedFile {
                outcome: file.outcome,
                asset: file.asset_id,
                sha256: file.sha256,
            };
            (name, file)
        });
        (id, files.collect())
    });
    Contents {
        albums: ws.albums().into_iter().collect(),
        assets,
        index: index_of(ws.db()),
        purged: ws.tombstones(),
        stack_labels: stacks
            .into_iter()
            .map(|id| (id, ws.stack_labels(id).unwrap()))
            .collect(),
        time_batches: ws
            .time_batches()
            .unwrap()
            .into_iter()
            .map(|batch| {
                let assets = batch.changes.iter().map(|change| change.asset_id);
                (batch.batch_id, assets.collect())
            })
            .collect(),
        imports: runs.collect(),
    }
}

/// Every original is whole, and every signature and key of the library holds: verifying an asset
/// seals its original again under the album key of its epoch, and compares.
fn assert_sound(ws: &Workspace) {
    let report = ws.check(true);
    assert_eq!(report.findings, []);
    assert_eq!(report.originals_hashed, ws.asset_ids().len());
    for id in ws.asset_ids() {
        assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept, "{id}");
    }
}

// ── The committed libraries ──────────────────────────────────────────────────

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// A golden library, on a copy that a test may change.
struct Golden {
    name: String,
    expected: Contents,
    dir: TempDir,
}

impl Golden {
    fn root(&self) -> PathBuf {
        self.dir.path().join("library")
    }

    fn open(&self) -> Workspace {
        Workspace::open(&self.root(), PASSPHRASE, KDF)
            .unwrap_or_else(|error| panic!("{} does not open: {error}", self.name))
    }

    /// The asset imported as `name`.
    fn asset(&self, name: &str) -> Uuid {
        let named = |asset: &Asset| asset.file_name.as_deref() == Some(name);
        let mut found = self
            .expected
            .assets
            .iter()
            .filter(|(_, asset)| named(asset));
        *found.next().unwrap_or_else(|| panic!("no {name}")).0
    }
}

fn golden_libraries() -> Vec<Golden> {
    let mut found = Vec::new();
    for entry in fs::read_dir(golden_dir()).unwrap() {
        let path = entry.unwrap().path();
        let file_name = path.file_name().unwrap().to_str().unwrap();
        let Some(name) = file_name.strip_suffix(".tar.gz") else {
            continue;
        };
        let dir = TempDir::new().unwrap();
        tar::Archive::new(GzDecoder::new(File::open(&path).unwrap()))
            .unpack(dir.path())
            .unwrap();
        let expected = File::open(golden_dir().join(format!("{name}.json"))).unwrap();
        found.push(Golden {
            name: name.to_owned(),
            expected: serde_json::from_reader(expected).unwrap(),
            dir,
        });
    }
    assert!(found.iter().any(|golden| golden.name == NEWEST));
    found
}

#[test]
fn a_golden_library_opens_whole() {
    for golden in golden_libraries() {
        let ws = golden.open();
        assert_eq!(contents_of(&ws), golden.expected, "{}", golden.name);
        assert_sound(&ws);
    }
}

/// An edit and an import on top of what an earlier build wrote change what they say and nothing
/// else, and are still there in the next process.
#[test]
fn a_golden_library_takes_edits_and_imports() {
    for golden in golden_libraries() {
        let edited = golden.asset("harbour.jpg");
        let source = golden.dir.path().join("new.png");
        fs::write(&source, png(40, 30)).unwrap();
        let (album, _) = golden.expected.albums.iter().next().unwrap();

        let mut ws = golden.open();
        ws.set_caption(&edited, "Written by a later build").unwrap();
        ws.set_rating(&edited, 2).unwrap();
        ws.tag_add(&edited, "later").unwrap();
        ws.set_cull(&edited, CullFlag::Reject).unwrap();
        let added = ws.import_asset(*album, &source).unwrap();
        ws.rotate_epoch(*album, &FeedRecords::default()).unwrap();
        drop(ws);

        let ws = golden.open();
        assert_sound(&ws);
        let mut now = contents_of(&ws);
        assert!(now.assets.remove(&added).is_some());
        assert!(now.index.remove(&added).is_some());
        let mut expected = golden.expected.clone();
        let asset = expected.assets.get_mut(&edited).unwrap();
        asset.caption = Some("Written by a later build".to_owned());
        asset.rating = Some(2);
        asset.tags.insert("later".to_owned());
        asset.cull = CullFlag::Reject;
        asset.records += 4;
        let (caption, tags) = (asset.caption.clone(), asset.tags.clone());
        let row = expected.index.get_mut(&edited).unwrap();
        (row.caption, row.rating, row.tags) = (caption, 2, tags);
        assert_eq!(now, expected, "{}", golden.name);
    }
}

#[test]
fn a_golden_library_rebuilds_its_index() {
    for golden in golden_libraries() {
        fs::remove_dir_all(golden.root().join("index")).unwrap();
        fs::create_dir(golden.root().join("index")).unwrap();
        let library = open_library(&golden.root()).unwrap();
        assert!(library.db.asset_ids().unwrap().is_empty());
        rebuild_index(&library).unwrap();
        // Before a workspace opens it, which would index what the rebuild left out.
        assert_eq!(index_of(&library.db), golden.expected.index);
        library.close().unwrap();

        let ws = golden.open();
        assert_eq!(contents_of(&ws), golden.expected, "{}", golden.name);
        assert_sound(&ws);
    }
}

/// The sealed metadata beside a photo gives its sidecar back, so the blobs and the album keys that
/// open them are read too.
#[test]
fn a_golden_library_gets_its_sidecars_back_from_the_sealed_metadata() {
    for golden in golden_libraries() {
        for (id, asset) in &golden.expected.assets {
            let folder = golden.root().join("media").join(&asset.folder);
            let sidecar = folder.join(format!("{}.sidecar.cbor", id.simple()));
            assert!(sidecar.is_file());
            fs::write(sidecar, b"damaged").unwrap();
        }
        let mut ws = golden.open();
        let report = ws.check(false);
        assert_eq!(report.findings.len(), golden.expected.assets.len());
        for finding in &report.findings {
            assert_eq!(finding.damage, Damage::SidecarUnreadable);
            assert!(ws.repair(finding).unwrap(), "{finding:?}");
        }
        drop(ws);

        let ws = golden.open();
        assert_eq!(contents_of(&ws), golden.expected, "{}", golden.name);
        assert_sound(&ws);
    }
}

// ── The page ─────────────────────────────────────────────────────────────────

fn layout_page() -> String {
    let page = "../capsule-docs/src/content/docs/design/filesystem/client.md";
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(page)).unwrap()
}

/// The text between backticks in `line`.
fn code_spans(line: &str) -> impl Iterator<Item = &str> {
    line.split('`').skip(1).step_by(2)
}

/// The paths in the first column of the layout table.
fn paths_on(page: &str) -> Vec<&str> {
    let layout = page.split("## Desktop Library Layout").nth(1).unwrap();
    let rows = layout.lines().skip_while(|line| !line.starts_with('|'));
    let rows = rows.take_while(|line| line.starts_with('|')).skip(2);
    rows.flat_map(|row| code_spans(row.split('|').nth(1).unwrap()))
        .collect()
}

/// Whether `path` is one that `pattern` of the table names: `…` is the two date folders, `{…}` is
/// a name without a dot, and a directory holds everything below it.
fn names(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('…', "{year}/{month}");
    let mut parts = path.split('/');
    let (pattern, below) = match pattern.strip_suffix('/') {
        Some(directory) => (directory, true),
        None => (pattern.as_str(), false),
    };
    pattern
        .split('/')
        .all(|part| parts.next().is_some_and(|name| names_part(part, name)))
        && (below || parts.next().is_none())
}

fn names_part(pattern: &str, name: &str) -> bool {
    let Some((before, rest)) = pattern.split_once('{') else {
        return pattern == name;
    };
    let (_, after) = rest.split_once('}').unwrap();
    let Some(name) = name.strip_prefix(before) else {
        return false;
    };
    let end = name.find('.').unwrap_or(name.len());
    // The placeholder takes at least one character. What follows it on the page is a dot, a dash
    // or nothing.
    (1..=end)
        .filter(|end| name.is_char_boundary(*end))
        .any(|end| names_part(after, &name[end..]))
}

#[test]
fn a_path_of_the_table_names_its_files_and_no_others() {
    let original = "media/{YYYY}/{YYYY-MM}/{uuid}.{ext}";
    assert!(names(original, "media/2024/2024-07/0190ab.jpg"));
    assert!(!names(original, "media/2024/2024-07/0190ab.receipts.cbor"));
    assert!(!names(original, "media/2024/2024-07/more/0190ab.jpg"));
    assert!(names(
        "media/…/{uuid}.sidecar.cbor",
        "media/2024/2024-07/0190ab.sidecar.cbor"
    ));
    assert!(names(".library/docs/", ".library/docs/albums/0190ab.cbor"));
    assert!(!names(".library/docs/", ".library/documents"));
    assert!(!names(".library/lock", ".library/lock/more"));
}

/// The files below `root`, and its empty directories with a slash at the end.
fn files_below(root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries: Vec<_> = fs::read_dir(&folder).unwrap().collect();
        let empty = entries.is_empty();
        let files = entries.into_iter().map(|entry| entry.unwrap().path());
        for path in files.chain(empty.then(|| folder.clone())) {
            if path.is_dir() && path != folder {
                folders.push(path);
                continue;
            }
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            let slash = if path == folder { "/" } else { "" };
            found.insert(format!("{}{slash}", name.replace('\\', "/")));
        }
    }
    found
}

/// The page says what a new library is made of, and `init_library` makes that and no more.
#[test]
fn a_new_library_is_what_the_layout_page_says() {
    let page = layout_page();
    let said = page
        .lines()
        .find_map(|line| line.strip_prefix("A new library holds "))
        .expect("the page says what a new library holds");
    let (said, _) = said.split_once(", and nothing else").unwrap();
    let said: BTreeSet<String> = code_spans(said).map(str::to_owned).collect();

    let dir = TempDir::new().unwrap();
    let root = dir.path().join("library");
    init_library(&root, "New").unwrap().close().unwrap();
    assert_eq!(files_below(&root), said);

    let paths = paths_on(&page);
    for file in &said {
        let named = paths
            .iter()
            .any(|path| *path == file || path.starts_with(file) || names(path, file));
        assert!(named, "{file} is not in the layout table");
    }
}

#[test]
fn every_file_of_a_golden_library_is_in_the_layout_table() {
    let page = layout_page();
    let paths = paths_on(&page);
    for golden in golden_libraries() {
        for file in files_below(&golden.root()) {
            let named = paths.iter().any(|path| names(path, &file));
            assert!(named, "{file} of {} is not in the table", golden.name);
        }
    }
}

/// SQLite's own files beside the catalog can hold committed rows after a kill, so the page names
/// them and does not leave them to the row of what may be deleted.
#[test]
fn the_files_of_an_open_catalog_have_a_row_of_their_own() {
    let page = layout_page();
    let paths = paths_on(&page);
    let golden = golden_libraries().remove(0);
    let mut ws = golden.open();
    ws.set_rating(&golden.asset("harbour.jpg"), 1).unwrap();

    let files = files_below(&golden.root());
    assert!(files.contains("index/library.sqlite-wal"), "{files:?}");
    for file in files.iter().filter(|file| file.starts_with("index/")) {
        let named = paths
            .iter()
            .any(|path| *path != "index/" && names(path, file));
        assert!(named, "{file} has no row of its own");
    }
}

/// A new library version comes with a golden library of its own.
#[test]
fn the_newest_golden_library_has_the_library_version_of_this_build() {
    let golden = golden_libraries()
        .into_iter()
        .find(|golden| golden.name == NEWEST)
        .unwrap();
    let version = read_library_version(&golden.root().join(".library/version.cbor")).unwrap();
    assert_eq!(version.version, CURRENT_LIBRARY_VERSION);
}

/// A library that somebody keeps may have a pinned format, so nobody records it again.
#[test]
fn a_pinned_golden_library_is_as_it_was_recorded() {
    for (name, archive, contents) in PINNED {
        for (ending, recorded) in [("tar.gz", archive), ("json", contents)] {
            let file = golden_dir().join(format!("{name}.{ending}"));
            let now = hash_bytes(&fs::read(&file).unwrap()).to_hex();
            assert_eq!(now, recorded, "{}", file.display());
        }
    }
}

/// Until a layout migrator exists, an older library is refused like a newer one. Neither is changed.
#[test]
fn a_library_of_another_version_is_refused_untouched() {
    let golden = golden_libraries().remove(0);
    let file = golden.root().join(".library/version.cbor");
    for version in [CURRENT_LIBRARY_VERSION - 1, CURRENT_LIBRARY_VERSION + 1] {
        write_library_version(&file, &LibraryVersionCbor { version }).unwrap();
        let before = bytes_below(&golden.root());
        let refused = Workspace::open(&golden.root(), PASSPHRASE, KDF);
        let error = refused.err().expect("another version is refused");
        assert!(error.to_string().contains(&version.to_string()), "{error}");
        assert!(bytes_below(&golden.root()) == before, "{version}");
    }
}

fn bytes_below(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let files = files_below(root).into_iter();
    let files = files.filter(|file| !file.ends_with('/'));
    files
        .map(|file| (file.clone(), fs::read(root.join(file)).unwrap()))
        .collect()
}

// ── The recorder ─────────────────────────────────────────────────────────────

/// A frame whose pixels differ, so that no two sizes give the same bytes.
fn encoded(encoder: &impl EncodeImage<Rgb8>, width: u32, height: u32) -> Vec<u8> {
    let size = Dimensions::new(width, height).unwrap();
    let samples: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| [x, y, x ^ y]))
        .map(|sample| u8::try_from(sample % 256).unwrap())
        .collect();
    let mut bytes = Vec::new();
    encoder
        .encode_image(ImageRef::<Rgb8>::new(&samples, size).unwrap(), &mut bytes)
        .unwrap();
    bytes
}

fn png(width: u32, height: u32) -> Vec<u8> {
    encoded(&PngEncoder::new(), width, height)
}

/// A JPEG whose EXIF has one field, the time it was taken, as `YYYY:MM:DD HH:MM:SS`.
fn jpeg_taken(width: u32, height: u32, taken: &str) -> Vec<u8> {
    assert_eq!(taken.len(), 19);
    // A TIFF header and a directory of one entry, which points at the EXIF directory of one entry,
    // which points at the text.
    let mut exif = b"II\x2A\0\x08\0\0\0\x01\0\x69\x87\x04\0\x01\0\0\0\x1A\0\0\0\0\0\0\0".to_vec();
    exif.extend(b"\x01\0\x03\x90\x02\0\x14\0\0\0\x2C\0\0\0\0\0\0\0");
    exif.extend(taken.as_bytes());
    exif.push(0);
    encoded(&JpegEncoder::new().with_exif(&exif), width, height)
}

/// Write `bytes` as `name` in `dir`, last changed at a fixed time.
fn source(dir: &Path, name: &str, bytes: &[u8]) {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    // 20 August 2019, 10:00 UTC.
    let changed = UNIX_EPOCH + Duration::from_hours(435_082);
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(changed).unwrap();
}

/// Import all of `dir` in one recorded run, as `capsule import` does.
fn import(ws: &mut Workspace, dir: &Path, import_mode: ImportMode) {
    let scan = scan_paths(&[dir.to_path_buf()]).unwrap();
    let config = ImportConfig {
        import_mode,
        ..ImportConfig::default()
    };
    let plan = plan(&scan, ws.db(), &config).unwrap();
    let done = execute(&plan, ws, &config, |_| {}, &CancellationToken::new()).unwrap();
    for (path, outcome) in &done.outcomes {
        let fine = matches!(
            outcome,
            ImportOutcome::Imported { .. }
                | ImportOutcome::DuplicateSkipped { .. }
                | ImportOutcome::CopySkipped { .. }
        );
        assert!(fine, "{}: {outcome:?}", path.display());
    }
}

fn asset_named(ws: &Workspace, name: &str) -> Uuid {
    let named = |id: &Uuid| {
        let sidecar = &ws.asset(id).unwrap().sidecar;
        sidecar.original_filename.as_deref() == Some(name)
    };
    let found: Vec<Uuid> = ws.asset_ids().into_iter().filter(named).collect();
    let [id] = found[..] else {
        panic!("{} assets are named {name}", found.len());
    };
    id
}

/// Make a library at `root` with at least one of everything that a library without a server and
/// without a hardware key writes and keeps.
fn write_library(root: &Path, photos: &Path) {
    let taken = civil::date(2021, 6, 1).at(12, 0, 0, 0);
    source(photos, "lake.cr3", &cr3(taken));
    source(
        photos,
        "lake.jpg",
        &jpeg_taken(320, 240, "2021:06:01 12:00:00"),
    );
    source(photos, "lake.cr3.dop", b"Sidecar = {}\n");
    source(
        photos,
        "harbour.jpg",
        &jpeg_taken(400, 300, "2022:02:03 04:05:06"),
    );
    source(
        photos,
        "second copy of harbour.jpg",
        &jpeg_taken(400, 300, "2022:02:03 04:05:06"),
    );
    source(photos, "undated.png", &png(300, 280));
    // Larger than a preview, so that it has a picture for each tier.
    source(
        photos,
        "coast.jpg",
        &jpeg_taken(3200, 64, "2022:02:06 04:05:06"),
    );
    source(photos, "clip.mov", &mov(*b"hvc1", 600, 20, 3000));
    // Originals with the endings of files Capsule writes.
    for name in ["notes.cbor", "notes.tmp", "notes.bin"] {
        source(photos, name, format!("the original {name}").as_bytes());
    }
    source(
        photos,
        "trashed.jpg",
        &jpeg_taken(80, 60, "2022:02:04 04:05:06"),
    );
    source(
        photos,
        "purged.jpg",
        &jpeg_taken(60, 80, "2022:02:05 04:05:06"),
    );

    let mut ws = Workspace::create_with_params(root, PASSPHRASE, KDF).unwrap();
    let default = ws.default_album_id();
    ws.ensure_album(default, "Imports").unwrap();
    import(&mut ws, photos, ImportMode::Copy);
    // Another run, over files the library already has.
    import(&mut ws, photos, ImportMode::Copy);
    // And one that renames its files in, whose record has a format of its own.
    let moved = photos.with_file_name("moved");
    fs::create_dir(&moved).unwrap();
    let taken = civil::date(2020, 5, 4).at(9, 0, 0, 0);
    source(&moved, "cliff.cr3", &cr3(taken));
    let cliff = jpeg_taken(200, 100, "2020:05:04 09:00:00");
    source(&moved, "cliff.jpg", &cliff);
    import(&mut ws, &moved, ImportMode::Relocate);
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);

    // The previews, which an import leaves for later.
    let previews = ws
        .make_missing_derivatives(&CancellationToken::new(), |_| ())
        .unwrap();
    // The two raws have no picture inside that decodes.
    assert_eq!((previews.previews, previews.failed.len()), (1, 2));

    let harbour = asset_named(&ws, "harbour.jpg");
    ws.set_caption(&harbour, "Boats").unwrap();
    ws.set_caption(&harbour, "Boats in the harbour").unwrap();
    ws.set_rating(&harbour, 4).unwrap();
    ws.tag_add(&harbour, "sea").unwrap();
    ws.tag_add(&harbour, "summer").unwrap();
    ws.tag_remove(&harbour, "summer").unwrap();
    ws.set_location(&harbour, 59.9, 10.7, EntryDatum::Wgs84)
        .unwrap();
    ws.set_cull(&harbour, CullFlag::Pick).unwrap();
    ws.set_hidden(&asset_named(&ws, "undated.png"), true)
        .unwrap();

    let lake = asset_named(&ws, "lake.jpg");
    let stack = stack_of(&ws, &lake).unwrap();
    ws.flag_stack(stack, CullFlag::Reject).unwrap();
    ws.add_stack_label(stack, "panorama").unwrap();
    let shift = TimeCorrection::Shift(SignedDuration::from_hours(1));
    let changes = ws.plan_time_correction(&[lake, harbour], &shift).unwrap();
    ws.apply_time_changes(changes).unwrap().unwrap();

    ws.soft_delete(&asset_named(&ws, "trashed.jpg"), None)
        .unwrap();
    let purged = asset_named(&ws, "purged.jpg");
    ws.soft_delete(&purged, None).unwrap();
    ws.purge(&purged).unwrap();

    // An album with a photo in each of two epochs.
    let trip = ws.create_album("Trip").unwrap();
    source(photos, "first epoch.png", &png(50, 40));
    source(photos, "second epoch.png", &png(40, 50));
    ws.import_asset(trip, &photos.join("first epoch.png"))
        .unwrap();
    ws.rotate_epoch(trip, &FeedRecords::default()).unwrap();
    ws.import_asset(trip, &photos.join("second epoch.png"))
        .unwrap();
}

/// Write the golden library [`NEWEST`]: a library of this build, and what this build reads in it.
#[test]
#[ignore = "records a fixture: CAPSULE_GOLDEN_RECORD=1 cargo test -p capsule-library --test golden_library -- --ignored"]
fn record_the_golden_library() {
    let archive = golden_dir().join(format!("{NEWEST}.tar.gz"));
    match std::env::var("CAPSULE_GOLDEN_RECORD").as_deref() {
        Ok("1") => assert!(
            !archive.exists(),
            "{} exists, and a library somebody keeps may have its format \
             (CAPSULE_GOLDEN_RECORD=overwrite if none can)",
            archive.display()
        ),
        Ok("overwrite") => {}
        _ => panic!("set CAPSULE_GOLDEN_RECORD=1 to record, or =overwrite to record again"),
    }
    let dir = TempDir::new().unwrap();
    let (root, photos) = (dir.path().join("library"), dir.path().join("photos"));
    fs::create_dir(&photos).unwrap();
    write_library(&root, &photos);

    // Archived as it was closed, before anything opens it again.
    fs::create_dir_all(golden_dir()).unwrap();
    let gzip = GzEncoder::new(File::create(&archive).unwrap(), Compression::best());
    let mut tar = tar::Builder::new(gzip);
    // No owner, permissions or times of the machine that records it.
    tar.mode(tar::HeaderMode::Deterministic);
    tar.append_dir_all("library", &root).unwrap();
    tar.into_inner().unwrap().finish().unwrap();

    let ws = Workspace::open(&root, PASSPHRASE, KDF).unwrap();
    assert_sound(&ws);
    let mut json = serde_json::to_string_pretty(&contents_of(&ws)).unwrap();
    json.push('\n');
    fs::write(golden_dir().join(format!("{NEWEST}.json")), json).unwrap();
}
