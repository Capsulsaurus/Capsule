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
use std::io::Cursor;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::{Action, DerivativeRole};
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::{EntryDatum, ImportMode, StackType};
use capsule_core::exif::live_photo::fixtures::{iphone_heic, iphone_mov};
use capsule_core::exif::raw_fixtures::cr3;
use capsule_core::media::video::fixtures::{mov, mov_recorded};
use capsule_core::sidecar::library_version::{CURRENT_LIBRARY_VERSION, LibraryVersionCbor};
use capsule_core::sidecar::{CullFlag, StackRole};
use capsule_library::db::DatabaseDriver;
use capsule_library::export::edit::Order;
use capsule_library::export::{Event, OriginalsHere, Selection};
use capsule_library::import::{
    CancellationToken, Exclusions, ImportConfig, ImportExecutionSummary, ImportOutcome,
    ImportProgressEvent, ImportRecords, ImportStage, ImportStop, RecordedOutcome, RunState,
    StageEvent, StageObserver, execute, plan, scan_paths_excluding,
};
use capsule_library::library::{init_library, open_library, rebuild_index};
use capsule_library::lifecycle::time_batch::TimeCorrection;
use capsule_library::lifecycle::{Damage, FeedRecords, Places, Previews, Workspace};
use capsule_library::places::Languages;
use capsule_library::sidecar_io::{read_library_version, write_library_version};
use exif::experimental::Writer;
use exif::{Field, In, Rational, SRational, Tag, Value};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use gamut_core::{Dimensions, EncodeImage, ImageRef, Rgb8};
use gamut_jpeg::JpegEncoder;
use gamut_png::PngEncoder;
use jiff::{SignedDuration, Timestamp, civil};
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
    "00f4956785d098b986ee02aaa113ee9949a640a7631a77f5c1c6d34d15770c3a",
    "397f0129b188a6910c76a3df09bd311d2b01e86f8f5bd5d80382b7e7ac0b240e",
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
    imports: BTreeMap<Uuid, ImportRun>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Asset {
    file_name: Option<String>,
    sha256: String,
    album: Uuid,
    /// The epoch whose key its newest record is sealed under.
    epoch: u32,
    /// What each signed record of its chain says was done.
    records: Vec<Action>,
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
    stack_type: Option<StackType>,
    stack_role: Option<StackRole>,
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
struct ImportRun {
    mode: ImportMode,
    state: RunState,
    /// By the paths they had.
    files: BTreeMap<String, ImportedFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ImportedFile {
    size: Option<u64>,
    modified: Option<Timestamp>,
    outcome: RecordedOutcome,
    asset: Option<Uuid>,
    sha256: Option<String>,
    reason: Option<String>,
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
    let stack = sidecar.stack_membership.get().and_then(Option::as_ref);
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
        records: state
            .chain
            .records()
            .iter()
            .map(|record| record.manifest.core.action)
            .collect(),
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
            "capture_tz": sidecar.capture_tz,
            "gps_capture": sidecar.gps_capture,
            "media_subtype": sidecar.media_subtype,
        }),
        location: sidecar.effective_gps().map(|gps| (gps.lat, gps.lon)),
        caption: sidecar.caption.get().cloned(),
        rating: sidecar.rating.get().copied(),
        tags: sidecar.tags_user.value(),
        cull: ws.cull_flag(id),
        hidden: ws.is_hidden(id),
        trashed: ws.is_trashed(id),
        stack: stack.map(|stack| stack.stack_id),
        stack_type: stack.map(|stack| stack.stack_type),
        stack_role: stack.map(|stack| stack.role),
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
        assert_eq!(run.damaged_lines, 0);
        let files = run.files.into_iter().map(|file| {
            // One is not Unicode, and only Unix gives its bytes back.
            let path = file.path.to_string_lossy().into_owned();
            let file = ImportedFile {
                size: file.size,
                modified: file.modified,
                outcome: file.outcome,
                asset: file.asset_id,
                sha256: file.sha256,
                reason: file.reason,
            };
            (path, file)
        });
        let run = ImportRun {
            mode: run.mode,
            state: run.state,
            files: files.collect(),
        };
        (id, run)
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
        asset.records.extend([Action::MetadataUpdate; 4]);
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

/// The assets that `runs` made of the files of one folder, by the names of those.
fn made_from(runs: &[&ImportRun], assets: &BTreeMap<Uuid, Asset>) -> BTreeMap<String, Uuid> {
    let files = runs.iter().flat_map(|run| &run.files);
    let files = files.filter(|(_, file)| file.outcome == RecordedOutcome::Imported);
    files
        .filter_map(|(path, file)| {
            let id = file.asset.unwrap();
            // One was purged since.
            let asset = assets.get(&id)?;
            assert_eq!(file.sha256.as_ref(), Some(&asset.sha256));
            Some((path.rsplit_once('/')?.1.to_owned(), id))
        })
        .collect()
}

/// What a person's own library has beside a plain import. The comparisons above hold what was
/// recorded, and this that it was recorded at all.
#[test]
fn the_newest_golden_library_has_what_a_used_one_has() {
    let mut libraries = golden_libraries().into_iter();
    let golden = libraries.find(|golden| golden.name == NEWEST).unwrap();
    let Contents {
        assets, imports, ..
    } = contents_of(&golden.open());
    // The runs over one folder, in their order.
    let runs_over = |folder: &str| -> Vec<&ImportRun> {
        let part = format!("/{folder}/");
        let over = |run: &&ImportRun| run.files.keys().any(|path| path.contains(&part));
        imports.values().filter(over).collect()
    };
    let states = |folder: &str| -> Vec<_> {
        let runs = runs_over(folder).into_iter();
        runs.map(|run| (run.mode, run.state)).collect()
    };
    let outcomes = |run: &ImportRun| -> BTreeMap<String, RecordedOutcome> {
        let name = |path: &str| path.rsplit_once('/').unwrap().1.to_owned();
        let files = run.files.iter();
        files
            .map(|(path, file)| (name(path), file.outcome))
            .collect()
    };
    let relocated = |state| (ImportMode::Relocate, state);
    let one_stack = |ids: &[Uuid], kind| {
        let stack = assets[&ids[0]].stack;
        assert!(stack.is_some());
        for id in ids {
            assert_eq!(assets[id].stack, stack);
            assert_eq!(assets[id].stack_type, Some(kind));
        }
    };

    // A relocating run, with a file it left because the library had it and one it could not take.
    assert_eq!(states("moved"), [relocated(RunState::Completed)]);
    let moved = made_from(&runs_over("moved"), &assets);
    one_stack(
        &[moved["cliff.cr3"], moved["cliff.jpg"]],
        StackType::RawJpeg,
    );
    let settings = &assets[&moved["cliff.cr3.dop"]];
    assert_eq!(settings.attached_to, Some(moved["cliff.cr3"]));
    assert!(assets[&moved["ridge.jpg"]].preview.is_some());
    let left = outcomes(runs_over("moved")[0]);
    assert_eq!(left["harbour again.jpg"], RecordedOutcome::Duplicate);
    assert_eq!(left["linked.jpg"], RecordedOutcome::LeftInPlace);

    // One that was stopped and one that was cut off, each gone on with.
    assert_eq!(
        states("stopped"),
        [RunState::Stopped, RunState::Completed].map(relocated)
    );
    assert_eq!(made_from(&runs_over("stopped"), &assets).len(), 3);
    assert_eq!(
        states("cut"),
        [RunState::Interrupted, RunState::Completed].map(relocated)
    );
    let of_the_cut = outcomes(runs_over("cut")[0]);
    assert_eq!(of_the_cut["glacier.jpg"], RecordedOutcome::Imported);
    assert_eq!(of_the_cut["glacier.cr3"], RecordedOutcome::Interrupted);
    // The two halves of the photo found each other again. One is in the trash since.
    let cut = made_from(&runs_over("cut"), &assets);
    let halves = [cut["glacier.cr3"], cut["glacier.jpg"]];
    one_stack(&halves, StackType::RawJpeg);
    assert_eq!(halves.map(|id| assets[&id].trashed), [false, true]);

    // What a program made of two photos, and both versions of the settings of one.
    let sent = made_from(&runs_over("photos"), &assets);
    let made = made_from(&runs_over("edit"), &assets);
    assert_eq!(made.len(), 4, "{made:?}");
    let stack = |id: Uuid| assets[&id].stack.expect("a stack");
    assert_eq!(stack(made["lake_edited.jpg"]), stack(sent["lake.cr3"]));
    assert_eq!(stack(made["coast_edited.png"]), stack(sent["coast.jpg"]));
    let settings = |id: Uuid| (assets[&id].attached_to, &assets[&id].sha256);
    let (old, new) = (
        settings(sent["lake.cr3.dop"]),
        settings(made["lake.cr3.dop"]),
    );
    assert_eq!((old.0, new.0), (Some(sent["lake.cr3"]), old.0));
    assert_ne!(old.1, new.1);
    let (of_the_result, _) = settings(made["coast_edited.png.dop"]);
    assert_eq!(of_the_result, Some(made["coast_edited.png"]));

    // A photo that came back from the trash.
    let restored = &assets[&sent["restored.jpg"]];
    assert!(!restored.trashed);
    assert_eq!(
        restored.records,
        [Action::Create, Action::Delete, Action::TrashRestore]
    );

    // What a phone writes, and files that an import cannot or may not take.
    let run = runs_over("phone")[0];
    let phone = made_from(&[run], &assets);
    one_stack(
        &[phone["live.HEIC"], phone["live.MOV"]],
        StackType::LivePhoto,
    );
    let trio = ["trio.HEIC", "trio.cr3", "trio.jpg"].map(|name| stack(phone[name]));
    assert_eq!(trio, [trio[0]; 3]);
    let facts = |name: &str| &assets[&phone[name]].facts;
    let tagged = facts("tagged.jpg");
    for (record, keys) in [
        (
            "capture_settings",
            &[
                "camera_make",
                "lens_make",
                "lens_model",
                "focal_length",
                "focal_length_35mm",
                "f_number",
                "exposure_time",
                "iso",
                "exposure_bias",
                "flash_fired",
            ][..],
        ),
        (
            "gps_capture",
            &["alt", "accuracy", "gps_time", "direction"][..],
        ),
        ("capture_tz", &["source", "zone", "zone_db"][..]),
    ] {
        for key in keys {
            assert!(!tagged[record][key].is_null(), "{record}.{key}: {tagged}");
        }
    }
    assert_eq!(facts("screenshot.jpg")["media_subtype"], "screenshot");
    assert_eq!(facts("dated.mov")["capture_source"], "container");
    let outcomes = outcomes(run);
    assert_eq!(outcomes["draft.tmp"], RecordedOutcome::Excluded);
    assert_eq!(outcomes["elsewhere"], RecordedOutcome::LinkNotFollowed);
    assert_eq!(outcomes["locked.jpg"], RecordedOutcome::Failed);
    let locked = run
        .files
        .iter()
        .find(|(path, _)| path.ends_with("locked.jpg"));
    assert!(locked.unwrap().1.reason.is_some());
    assert!(phone.contains_key("caf\u{FFFD}.jpg"), "{phone:?}");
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
    let config = ImportConfig {
        import_mode,
        ..ImportConfig::default()
    };
    let done = import_as(ws, dir, &config, &CancellationToken::new(), |_| {});
    assert_eq!(done.stopped, None);
    assert_eq!(not_taken(&done), [] as [String; 0]);
}

/// The names of the files that `done` neither imported nor had.
fn not_taken(done: &ImportExecutionSummary) -> Vec<String> {
    let outcomes = done.outcomes.iter().filter(|(_, outcome)| {
        !matches!(
            outcome,
            ImportOutcome::Imported { .. } | ImportOutcome::DuplicateSkipped { .. }
        )
    });
    let name = |path: &PathBuf| path.file_name().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<_> = outcomes.map(|(path, _)| name(path)).collect();
    names.sort();
    names
}

fn import_as(
    ws: &mut Workspace,
    dir: &Path,
    config: &ImportConfig,
    cancel: &CancellationToken,
    on_event: impl Fn(ImportProgressEvent),
) -> ImportExecutionSummary {
    let left_out = Exclusions::new(&["draft.tmp"]).unwrap();
    let scan = scan_paths_excluding(&[dir.to_path_buf()], &left_out).unwrap();
    let plan = plan(&scan, ws.db(), config).unwrap();
    execute(&plan, ws, config, on_event, cancel).unwrap()
}

fn files_in(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

/// Relocate all of `dir` in two runs: one that is stopped after its first file, as by Ctrl-C, and one
/// that goes on to the end.
fn import_with_a_stop(ws: &mut Workspace, dir: &Path) {
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        ..ImportConfig::default()
    };
    let cancel = CancellationToken::new();
    let before = files_in(dir);
    let done = import_as(ws, dir, &config, &cancel, |event| {
        if matches!(event, ImportProgressEvent::CandidateCompleted { .. }) {
            cancel.cancel();
        }
    });
    assert_eq!(done.stopped, Some(ImportStop::Cancelled));
    assert_eq!(files_in(dir), before - 1);
    import(ws, dir, ImportMode::Relocate);
    assert_eq!(files_in(dir), 0);
}

const CHILD: &str = "CAPSULE_GOLDEN_CHILD";

/// Ends the process, with nothing closed or cleaned up, while it signs its second file.
struct EndAtTheSecond(AtomicUsize);

impl StageObserver for EndAtTheSecond {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn stage(&self, event: StageEvent) {
        if event.stage == ImportStage::Signing && self.0.fetch_add(1, Ordering::SeqCst) == 1 {
            std::process::exit(CUT_OFF);
        }
    }
}

/// The exit code of a process that [`EndAtTheSecond`] ended.
const CUT_OFF: i32 = 86;

/// The half of [`import_with_a_cut`] that is cut off: it does something only there, in a process of
/// its own.
#[test]
fn a_child_whose_import_is_cut_off() {
    let Ok(told) = std::env::var(CHILD) else {
        return;
    };
    let (root, dir) = told.split_once('\n').unwrap();
    let mut ws = Workspace::open(Path::new(root), PASSPHRASE, KDF).unwrap();
    ws.observe_import(Some(Arc::new(EndAtTheSecond(AtomicUsize::new(0)))));
    import(&mut ws, Path::new(dir), ImportMode::Relocate);
}

/// Relocate the two files in `dir`, which are one photo, in two runs: one whose process ends between
/// them, so that its record has no end, and one after the next open.
fn import_with_a_cut(ws: Workspace, dir: &Path) -> Workspace {
    let root = ws.root().to_path_buf();
    drop(ws);
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_child_whose_import_is_cut_off"])
        .env(
            CHILD,
            format!("{}\n{}", root.to_str().unwrap(), dir.to_str().unwrap()),
        )
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(CUT_OFF), "{child:?}");

    let mut ws = Workspace::open(&root, PASSPHRASE, KDF).unwrap();
    // The first is in the library, and the open put the second back.
    assert_eq!(files_in(dir), 1);
    import(&mut ws, dir, ImportMode::Relocate);
    assert_eq!(files_in(dir), 0);
    ws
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
    source(
        photos,
        "restored.jpg",
        &jpeg_taken(70, 60, "2022:02:07 04:05:06"),
    );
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
    source(&moved, "cliff.cr3.dop", b"Sidecar = { cliff }\n");
    let harbour = jpeg_taken(400, 300, "2022:02:03 04:05:06");
    source(&moved, "harbour again.jpg", &harbour);
    // Larger than a preview, which this run leaves for later.
    let ridge = jpeg_taken(3100, 64, "2020:05:06 09:00:00");
    source(&moved, "ridge.jpg", &ridge);
    let config = ImportConfig {
        import_mode: ImportMode::Relocate,
        previews: Previews::Later,
        ..ImportConfig::default()
    };
    // A file with a second name elsewhere cannot be renamed in.
    let linked = jpeg_taken(120, 60, "2020:05:07 09:00:00");
    source(&moved, "linked.jpg", &linked);
    fs::hard_link(
        moved.join("linked.jpg"),
        photos.with_file_name("second name.jpg"),
    )
    .unwrap();
    let done = import_as(&mut ws, &moved, &config, &CancellationToken::new(), |_| {});
    assert_eq!(not_taken(&done), ["linked.jpg"]);
    // It stays, and so does one that the library had.
    assert_eq!(files_in(&moved), 2);

    let stopped = photos.with_file_name("stopped");
    fs::create_dir(&stopped).unwrap();
    for (name, width) in [("one.jpg", 90), ("two.jpg", 91), ("three.jpg", 92)] {
        let bytes = jpeg_taken(width, 60, "2020:06:01 09:00:00");
        source(&stopped, name, &bytes);
    }
    import_with_a_stop(&mut ws, &stopped);

    let cut = photos.with_file_name("cut");
    fs::create_dir(&cut).unwrap();
    let taken = civil::date(2020, 7, 4).at(9, 0, 0, 0);
    source(&cut, "glacier.cr3", &cr3(taken));
    let glacier = jpeg_taken(210, 100, "2020:07:04 09:00:00");
    source(&cut, "glacier.jpg", &glacier);
    let mut ws = import_with_a_cut(ws, &cut);
    import_from_a_phone(&mut ws, &photos.with_file_name("phone"));

    // The preview that was left for later.
    let previews = ws
        .make_missing_derivatives(&CancellationToken::new(), |_| ())
        .unwrap();
    assert_eq!(previews.previews, 1);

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
    edit_elsewhere(&mut ws, &photos.with_file_name("edit"));

    ws.soft_delete(&asset_named(&ws, "trashed.jpg"), None)
        .unwrap();
    ws.soft_delete(&asset_named(&ws, "glacier.jpg"), None)
        .unwrap();
    let restored = asset_named(&ws, "restored.jpg");
    ws.soft_delete(&restored, None).unwrap();
    ws.restore(&restored).unwrap();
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

fn ratios(values: &[(u32, u32)]) -> Value {
    let ratio = |&(num, denom)| Rational { num, denom };
    Value::Rational(values.iter().map(ratio).collect())
}

/// A JPEG with these EXIF fields.
fn jpeg_with(width: u32, height: u32, fields: Vec<(Tag, Value)>) -> Vec<u8> {
    let field = |(tag, value)| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    };
    let fields: Vec<Field> = fields.into_iter().map(field).collect();
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut exif = Cursor::new(Vec::new());
    writer.write(&mut exif, true).unwrap();
    let encoder = JpegEncoder::new().with_exif(exif.get_ref());
    encoded(&encoder, width, height)
}

/// Import a folder of what a phone writes, with some files that are not taken.
fn import_from_a_phone(ws: &mut Workspace, dir: &Path) {
    let ascii = |text: &str| Value::Ascii(vec![text.as_bytes().to_vec()]);
    fs::create_dir(dir).unwrap();
    // No offset, so that the zone is looked up by the position, in Paris.
    let tagged = vec![
        (Tag::Make, ascii("Phone Maker")),
        (Tag::Model, ascii("Phone 1")),
        (Tag::LensMake, ascii("Lens Maker")),
        (Tag::LensModel, ascii("Main camera")),
        (Tag::DateTimeOriginal, ascii("2023:07:14 21:30:15")),
        (Tag::FocalLength, ratios(&[(57, 10)])),
        (Tag::FocalLengthIn35mmFilm, Value::Short(vec![26])),
        (Tag::FNumber, ratios(&[(16, 10)])),
        (Tag::ExposureTime, ratios(&[(1, 120)])),
        (Tag::PhotographicSensitivity, Value::Short(vec![64])),
        (
            Tag::ExposureBiasValue,
            Value::SRational(vec![SRational { num: -1, denom: 3 }]),
        ),
        (Tag::Flash, Value::Short(vec![1])),
        (Tag::GPSLatitudeRef, ascii("N")),
        (Tag::GPSLatitude, ratios(&[(48, 1), (51, 1), (30, 1)])),
        (Tag::GPSLongitudeRef, ascii("E")),
        (Tag::GPSLongitude, ratios(&[(2, 1), (17, 1), (40, 1)])),
        (Tag::GPSAltitudeRef, Value::Byte(vec![0])),
        (Tag::GPSAltitude, ratios(&[(355, 10)])),
        (Tag::GPSHPositioningError, ratios(&[(47, 10)])),
        (Tag::GPSDateStamp, ascii("2023:07:14")),
        (Tag::GPSTimeStamp, ratios(&[(19, 1), (30, 1), (14, 1)])),
        (Tag::GPSImgDirectionRef, ascii("T")),
        (Tag::GPSImgDirection, ratios(&[(1234, 10)])),
    ];
    source(dir, "tagged.jpg", &jpeg_with(300, 200, tagged));
    let comment = b"ASCII\0\0\0Screenshot".to_vec();
    let screenshot = vec![
        (Tag::DateTimeOriginal, ascii("2023:07:15 08:00:00")),
        (Tag::UserComment, Value::Undefined(comment, 0)),
    ];
    source(dir, "screenshot.jpg", &jpeg_with(200, 300, screenshot));
    // 1 August 2022, 10:00 UTC, in seconds since 1904.
    source(dir, "dated.mov", &mov_recorded(3_742_192_800, None));
    let pair = "0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0";
    source(dir, "live.HEIC", &iphone_heic(pair));
    source(dir, "live.MOV", &iphone_mov(pair));
    let taken = civil::date(2023, 7, 16).at(12, 0, 0, 0);
    source(dir, "trio.HEIC", &iphone_heic("not of a pair"));
    source(dir, "trio.cr3", &cr3(taken));
    let trio = jpeg_taken(130, 90, "2023:07:16 12:00:00");
    source(dir, "trio.jpg", &trio);

    source(dir, "draft.tmp", b"left out");
    source(dir, "locked.jpg", b"not to be read");
    let cafe = jpeg_taken(110, 70, "2023:07:17 12:00:00");
    source(dir, "cafe.jpg", &cafe);
    make_awkward(dir);

    let config = ImportConfig::default();
    let done = import_as(ws, dir, &config, &CancellationToken::new(), |_| {});
    assert_eq!(
        not_taken(&done),
        ["draft.tmp", "elsewhere", "locked.jpg"],
        "root can read everything, so record as another user"
    );
}

/// Give a file in `dir` a name that is not Unicode, lock another, and add a link to a folder.
#[cfg(unix)]
fn make_awkward(dir: &Path) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let name = OsStr::from_bytes(b"caf\xE9.jpg");
    fs::rename(dir.join("cafe.jpg"), dir.join(name)).unwrap();
    symlink(dir.parent().unwrap(), dir.join("elsewhere")).unwrap();
    let nobody = fs::Permissions::from_mode(0o000);
    fs::set_permissions(dir.join("locked.jpg"), nobody).unwrap();
}

#[cfg(not(unix))]
fn make_awkward(_: &Path) {
    panic!("record the library on Unix, where a name need not be Unicode");
}

/// Send a photo with a stack and one without to the edit folder `folder`, and collect what a program
/// makes there.
fn edit_elsewhere(ws: &mut Workspace, folder: &Path) {
    let photos = ["lake.cr3", "coast.jpg"].map(|name| asset_named(ws, name));
    let order = Order {
        selection: Selection::Assets(photos.to_vec()),
        include_hidden: false,
        dry_run: false,
    };
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    let on_event = &mut |_: Event<'_>| ControlFlow::Continue(());
    let sent = ws.send_to_edit(order, folder, places, &mut OriginalsHere, on_event);
    assert!(sent.unwrap().is_complete());

    // A picture of each photo, the settings of one, and other settings of the raw than it had.
    let lake = jpeg_taken(310, 230, "2021:06:01 12:00:00");
    source(folder, "lake_edited.jpg", &lake);
    source(folder, "lake.cr3.dop", b"Sidecar = { edited }\n");
    source(folder, "coast_edited.png", &png(310, 64));
    source(folder, "coast_edited.png.dop", b"Sidecar = { coast }\n");
    let collected = ws.collect_edits(folder, false, &|| {}).unwrap();
    assert!(collected.is_complete(), "{collected:?}");
    assert_eq!(collected.collected.len(), 4, "{collected:?}");
    assert!(collected.collected.iter().all(|file| file.stacked));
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
