//! The acceptance for `capsule import`: what one process imports, a **different
//! process** reconstructs from the library directory alone.
//!
//! Every step below spawns the real `capsule` binary (`CARGO_BIN_EXE_capsule`, the path Cargo
//! hands integration tests of the crate that declares the bin). `capsule library init`,
//! `capsule import`, `capsule cull` and `capsule library rebuild` each get their own process,
//! and the only thing they share is the library directory on disk. That is the whole point:
//! what is being proved is that state survives a *new process*, and an in-process second
//! `Workspace::open` cannot tell durable state apart from state that merely survived in a
//! `HashMap`. A process boundary can — which is why this is a subprocess test, and why (like
//! `cull_round_trip.rs`, whose pattern it follows) it needs no test dependency to be one.
//!
//! **The read-back step is `capsule cull`, not `capsule list`.** `capsule list` takes no
//! `--library`: it reports what the *sync feed* has delivered into the CLI's own database under
//! the user's data directory, so it can say nothing about an offline import. That gap is pinned
//! by [`capsule_list_reports_the_sync_feed_not_the_library`] rather than papered over.
//!
//! **The fixture image.** A synthesized 8×8 baseline JPEG (see [`synthetic_jpeg`]) carrying a
//! real EXIF APP1 segment — no committed binary. The CLI links `capsule-core` with default
//! features, and `native` implies `media`, so this path **does** decode pixels: the import
//! reports `DerivativeStatus::Decoded`, writes a chromahash `lqip` into the signed sidecar, and
//! signs a thumbnail-tier derivative. At 8×8 the source is
//! well inside the 256 px thumbnail cap, so that derivative is the signed `format = "original"`
//! sentinel rather than a re-encode — which is exactly the contract's redundant-derivative rule
//! and worth pinning end to end.
//!
//! The EXIF assertions are still the load-bearing ones, because neither the GPS fix nor the
//! capture time exists anywhere but inside the APP1 segment `synthetic_jpeg` wrote. The 8×8
//! dimensions now come from decoded pixels *and* agree with the EXIF tags, which is the
//! stronger statement: the two independent readings of the fixture match.
//!
//! **Argon2id.** `capsule library init` does not create the account — the first `capsule import`
//! does, at `DeviceTier::Normal` (256 MiB, t=3), which costs ~5 s per unlock in a debug build and
//! would dominate this test several times over. So the fixture seeds the account itself, once,
//! in-process at a fast cost. That is not a shortcut around the CLI's real work: `pwkdf` records
//! the wrap-time parameters inside the wrapped blob and `unwrap` reads them back, so every
//! spawned `capsule` below runs the full recorded unlock regardless of the tier the CLI passes
//! for a *first-time* account.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use capsule_core::crypto::hash;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::crypto::provenance::{Action, ProvenanceRecord};
use capsule_core::domain::{GpsDatum, StackType};
use capsule_core::media::video::fixtures::{avi_recorded, mov, mov_recorded};
use capsule_core::sidecar::{
    CullFlag, RegionShape, SIDECAR_SCHEMA_V1, SidecarV1, StackMembership, StackRole, live_region,
};
use capsule_library::db::AssetRow;
use capsule_library::library::open_library;
use capsule_library::lifecycle::Workspace;
use jiff::Timestamp;
use uuid::Uuid;

const PASSPHRASE: &str = "import-round-trip-passphrase";

/// Fast Argon2id for the fixture account; see the module header for why this does not weaken
/// what the spawned processes below actually run.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// The EXIF fix baked into [`synthetic_jpeg`]: 48°51'29.6"N, 2°17'40.2"W.
const EXIF_LAT: f64 = 48.0 + 51.0 / 60.0 + 29.6 / 3600.0;
const EXIF_LON: f64 = -(2.0 + 17.0 / 60.0 + 40.2 / 3600.0);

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

/// Run the real binary once. `home` redirects the CLI's config/data/cache directories, which
/// otherwise resolve under the developer's own home — no spawn here may read or write those.
fn spawn(home: &Path, args: &[&str], passphrase_stdin: bool) -> Output {
    let child = start(home, args, passphrase_stdin);
    child.wait_with_output().expect("wait for capsule")
}

/// [`spawn`] without waiting for its end.
fn start(home: &Path, args: &[&str], passphrase_stdin: bool) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        // Colour codes would make the stdout assertions brittle; the CLI honours NO_COLOR.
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
    if passphrase_stdin {
        child
            .stdin
            .as_mut()
            .expect("stdin piped")
            .write_all(format!("{PASSPHRASE}\n").as_bytes())
            .expect("write passphrase");
    }
    // Nothing more comes, and a child that asks for more must not wait for it.
    drop(child.stdin.take());
    child
}

/// The stdout of one successful `capsule` run.
fn capsule(home: &Path, args: &[&str], passphrase_stdin: bool) -> String {
    let out = spawn(home, args, passphrase_stdin);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "capsule {args:?} failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

// ── The fixture ──────────────────────────────────────────────────────────────

/// A library created by a real `capsule library init`, a source directory holding one
/// synthesized JPEG, and a fast-Argon2id account seeded into the library.
struct Fixture {
    _scratch: ScratchDir,
    home: PathBuf,
    library: PathBuf,
    source: PathBuf,
    /// The de facto album `capsule import` resolves — derived from the master key, so it is a
    /// fact about the account on disk, not about any one process.
    album: Uuid,
    image: Vec<u8>,
}

impl Fixture {
    /// `capsule import <source> --library <library>`, asserting the one candidate landed.
    fn import(&self) -> String {
        let out = self.run(
            &[
                "import",
                path(&self.source),
                "--library",
                path(&self.library),
                "--passphrase-stdin",
            ],
            true,
        );
        assert!(
            out.contains("Done:\n  1 file was imported\n"),
            "stdout:\n{out}"
        );
        out
    }

    fn run(&self, args: &[&str], passphrase_stdin: bool) -> String {
        capsule(&self.home, args, passphrase_stdin)
    }
}

/// `&str` view of a path built from `temp_dir()` + a nanoid, so it is always UTF-8.
fn path(p: &Path) -> &str {
    p.to_str().expect("scratch paths are UTF-8")
}

/// **Process 1** — `capsule library init` — plus the fast-cost account the module header explains.
fn fixture() -> Fixture {
    let scratch = ScratchDir::new();
    let home = scratch.path().join("home");
    let library = scratch.path().join("library");
    let source = scratch.path().join("source");
    std::fs::create_dir_all(&home).expect("create scratch home");
    std::fs::create_dir_all(&source).expect("create source dir");
    let image = synthetic_jpeg();
    std::fs::write(source.join("photo.jpg"), &image).expect("write fixture image");

    let out = capsule(
        &home,
        &["library", "init", path(&library), "--name", "Round trip"],
        false,
    );
    assert!(out.contains("Library created at"), "stdout:\n{out}");

    // Seeding the account is the one in-process step, and it is deliberately *before* the first
    // spawn that needs it: `Workspace::open` on an account-less library mints the account at the
    // parameters it is handed. Dropping the workspace releases the library lock the spawned
    // processes need.
    let album = {
        let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF)
            .expect("seed the fixture account");
        ws.default_album_id()
    };

    Fixture {
        _scratch: scratch,
        home,
        library,
        source,
        album,
        image,
    }
}

// ── Reading the library back from disk ───────────────────────────────────────

/// The folder of the pictures of the photos in `month`, a folder of `media/`.
fn pictures_of(library: &Path, month: &Path) -> PathBuf {
    let month = month.strip_prefix(library.join("media"));
    library.join("derivatives").join(month.expect("in media/"))
}

/// The `media/{YYYY}/{YYYY-MM}` bucket and asset id of the library's single asset, found by its
/// provenance chain — the per-asset anchor `Workspace::open` and `rebuild_index` both key off.
fn sole_asset_on_disk(library: &Path) -> (PathBuf, Uuid) {
    let mut found: Vec<(PathBuf, Uuid)> = Vec::new();
    let mut stack = vec![library.join("media")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".provenance.cbor") else {
                continue;
            };
            let id = Uuid::parse_str(stem).expect("provenance file is named by its asset id");
            found.push((dir.clone(), id));
        }
    }
    assert_eq!(
        found.len(),
        1,
        "expected exactly one asset, found {found:?}"
    );
    found.remove(0)
}

/// The index row for `asset_id`, read by opening the library's own SQLite index from disk.
/// The `Library` guard is dropped before returning, releasing the library lock.
fn index_row(library: &Path, asset_id: &Uuid) -> Option<AssetRow> {
    let lib = open_library(library).expect("open the library index");
    lib.db
        .find_by_uuid(&asset_id.to_string())
        .expect("query the library index")
}

/// Delete the SQLite index — the exact disaster `capsule library rebuild` exists for.
fn destroy_index(library: &Path) {
    let db = library.join("index").join("library.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let mut path = db.clone().into_os_string();
        path.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(path));
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// The "Done when" for `capsule import`.** Import in one process; read the asset back in a
/// second that shares nothing but the directory; then check that what is on disk is the full
/// signed artifact set, in the layout the design fixes, carrying the metadata the importer
/// parsed out of the source file.
#[test]
fn an_import_is_reconstructed_by_a_later_process_from_disk_alone() {
    let fx = fixture();

    // ── Process 2: import. ──
    fx.import();

    let (bucket, asset_id) = sole_asset_on_disk(&fx.library);

    // ── Process 3: read the library back. A fresh `Workspace::open` in a fresh process must
    //    recover the album key, the authority, and this asset from disk, or it sees nothing. ──
    let view = fx.run(
        &[
            "cull",
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--filter",
            "neutral",
        ],
        true,
    );
    assert!(
        view.contains("Cull view: 0 pick, 1 neutral, 0 reject"),
        "a new process must see the imported asset\nstdout:\n{view}"
    );
    assert!(
        view.contains(&asset_id.to_string()),
        "the reopened library must name the asset the import wrote\nstdout:\n{view}"
    );

    // ── The artifacts, beside the original, in `media/{YYYY}/{YYYY-MM}/`. ──
    let simple = asset_id.simple().to_string();
    for name in [
        format!("{simple}.jpg"),             // the original
        format!("{simple}.sidecar.cbor"),    // the signed sidecar
        format!("{simple}.provenance.cbor"), // the append-only chain
        format!("{simple}.metadata.bin"),    // the sealed metadata blob
    ] {
        assert!(
            bucket.join(&name).is_file(),
            "{name} must exist beside the original in {}",
            bucket.display()
        );
    }
    assert_eq!(
        std::fs::read(bucket.join(format!("{simple}.jpg"))).expect("read the stored original"),
        fx.image,
        "the stored original must be the bytes that were imported"
    );

    // ── The signed record of the derivatives, beside the other records. ──
    //
    // The fixture is 8×8, well inside both tiers' caps, so each tier is satisfied by the signed
    // `format = "original"` sentinel — the contract's redundant-derivative rule.
    // A sentinel *references* the original, so what lands is its signed manifest and no bytes:
    // copying them would put this fixture's EXIF, GPS fix included, into a derivative blob.
    let derivatives = pictures_of(&fx.library, &bucket);
    let bundle = bucket.join(format!("{simple}.derivatives.cbor"));
    assert!(
        bundle.is_file(),
        "a signed derivative-manifest bundle must exist in {}",
        bucket.display()
    );
    assert!(
        !derivatives.exists(),
        "the sentinels write their manifests and no derivative bytes"
    );

    // ── The signed sidecar, decoded from disk. ──
    let bytes =
        std::fs::read(bucket.join(format!("{simple}.sidecar.cbor"))).expect("read the sidecar");
    let sidecar =
        SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).expect("decode the sidecar");
    assert_eq!(sidecar.uuid, asset_id);
    assert_eq!(sidecar.content_type, "image/jpeg");
    assert_eq!(
        sidecar.hash,
        hash::hash_bytes(&fx.image),
        "the sidecar commits to the content address of the imported plaintext"
    );
    assert!(
        sidecar.signature.is_some(),
        "imports land on the signed path, never the legacy unsigned sidecar"
    );

    // The EXIF the importer genuinely parsed: neither value exists anywhere but inside the
    // APP1 segment `synthetic_jpeg` wrote, so a stub input could not produce them.
    let dimensions = sidecar
        .dimensions
        .as_ref()
        .expect("dimensions come from the decoded pixels, and agree with the EXIF tags");
    assert_eq!((dimensions.width, dimensions.height), (8, 8));

    // The LQIP producer ran on the decoded pixels: a 32-byte chromahash payload at
    // `LQIP_FORMAT_V2`, inside the *signed* sidecar.
    let lqip = sidecar
        .lqip
        .as_ref()
        .expect("a decodable still carries a chromahash placeholder");
    assert_eq!(
        lqip.chromahash.len(),
        32,
        "chromahash's DEFAULT_TIER is exactly 32 bytes"
    );
    assert_eq!(lqip.format_version, 2, "the sidecar LQIP format version");
    let gps = sidecar.gps.as_ref().expect("the EXIF GPS fix");
    assert!(
        (gps.lat - EXIF_LAT).abs() < 1e-6 && (gps.lon - EXIF_LON).abs() < 1e-6,
        "the EXIF GPS rationals must survive as the sidecar fix, got {gps:?}"
    );
    // The altitude beside the fix survives into the signed sidecar's `gps_capture` (#986).
    let altitude = sidecar
        .gps_capture
        .as_ref()
        .and_then(|capture| capture.alt.clone())
        .expect("the EXIF altitude");
    assert_eq!(altitude.m, 35.25);
    assert_eq!(
        altitude.reference,
        capsule_core::sidecar::gps_capture::HeightReference::Msl
    );
    // ... and the reference client reports it: `capsule show --json` carries it beside the fix.
    let shown = fx.run(
        &[
            "show",
            &asset_id.to_string(),
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ],
        true,
    );
    assert!(
        shown.contains("\"altitude_m\": 35.25") && shown.contains("\"altitude_ref\": \"MSL\""),
        "show --json must report the imported altitude:\n{shown}"
    );

    // The bucket is not an arbitrary directory: it is the one `media_dir` derives from this
    // asset's own capture timestamp, which is what makes the layout reconstructible.
    let captured: Timestamp = sidecar
        .capture_timestamp
        .parse()
        .expect("capture_timestamp is RFC 3339");
    let date = captured.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    assert_eq!(
        bucket,
        fx.library
            .join("media")
            .join(format!("{:04}", date.year()))
            .join(format!("{:04}-{:02}", date.year(), date.month())),
        "the asset must live in the month bucket its capture timestamp names"
    );

    // ── The provenance chain: one signed `create` naming the derived de facto album. ──
    let bytes = std::fs::read(bucket.join(format!("{simple}.provenance.cbor")))
        .expect("read the provenance chain");
    let records: Vec<ProvenanceRecord> =
        capsule_core::cbor::from_slice(&bytes).expect("decode the provenance chain");
    assert_eq!(records.len(), 1, "a fresh import is a chain of one");
    let core = &records[0].manifest.core;
    assert_eq!(core.file_id, asset_id);
    assert_eq!(core.album_id, fx.album, "the derived de facto album");
    assert_eq!(core.action, Action::Create);
    assert_eq!(core.plaintext_size as usize, fx.image.len());
    assert!(
        records[0].prior_provenance_hash.is_none(),
        "the create is the head of a new chain"
    );
}

/// `capsule library rebuild` reconstructs the index of a *signed* library — the
/// case that was rebuilding zero rows — and it does so in a process that starts from nothing but
/// the sidecars and chains on disk.
#[test]
fn library_rebuild_reconstructs_the_index_in_a_new_process() {
    let fx = fixture();
    fx.import();
    let (_bucket, asset_id) = sole_asset_on_disk(&fx.library);

    // The row the importing process wrote, read back from its SQLite file.
    assert!(
        index_row(&fx.library, &asset_id).is_some(),
        "import writes through to the queryable index"
    );

    destroy_index(&fx.library);
    assert!(
        index_row(&fx.library, &asset_id).is_none(),
        "the index must actually be gone before the rebuild is asked to earn its keep"
    );

    // ── A new process rebuilds it. ──
    let out = capsule(&fx.home, &["library", "rebuild", path(&fx.library)], false);
    assert!(out.contains("Index rebuilt successfully"), "stdout:\n{out}");

    let row = index_row(&fx.library, &asset_id)
        .expect("a signed library must rebuild its rows, not zero of them");
    assert_eq!(row.uuid, asset_id.to_string());
    assert_eq!(row.asset_type, "photo");
    assert_eq!(
        row.album_id.as_deref(),
        Some(fx.album.to_string().as_str()),
        "the owning album is replayed from the provenance chain, not guessed"
    );
    assert_eq!(
        row.hash_sha256,
        hash::hash_bytes(&fx.image).to_hex(),
        "the rebuilt row addresses the same content the sidecar signed"
    );
    assert_eq!((row.width, row.height), (Some(8), Some(8)));
    assert!(!row.is_deleted, "a live asset must not rebuild as trashed");
    assert!(
        !row.is_hidden,
        "a never-written `hidden` register rebuilds as visible"
    );

    // And the workspace's own restore never depended on the index: a further process still sees
    // the asset, because `Workspace::open` reconstructs it from the sidecars.
    let view = fx.run(
        &[
            "cull",
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--filter",
            "neutral",
        ],
        true,
    );
    assert!(
        view.contains("Cull view: 0 pick, 1 neutral, 0 reject"),
        "stdout:\n{view}"
    );
}

/// `capsule list` is the **sync feed's** view, not the library's: it takes no `--library` and
/// reads the CLI's own database under the user's data directory. A locally imported asset is
/// therefore invisible to it, which is why the round trip above reads back through `capsule
/// cull`. Pinned here so the gap is a stated fact rather than a surprise.
/// Invariant 7 at the command line (#671): without a server, `import --move` imports, keeps
/// the source, and says so. The library copy is not custody.
#[test]
fn import_move_without_a_server_keeps_the_source_and_says_so() {
    let fx = fixture();
    let ran = spawn(
        &fx.home,
        &[
            "import",
            path(&fx.source),
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--move",
        ],
        true,
    );

    assert!(ran.status.success());
    let (out, told) = (
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr),
    );
    assert!(
        out.contains("Done:\n  1 file was imported\n"),
        "stdout:\n{out}"
    );
    assert!(
        told.contains(
            "Kept 1 source files: --move deletes a source only once the server holds it."
        ),
        "stderr:\n{told}"
    );
    assert_eq!(
        std::fs::read(fx.source.join("photo.jpg")).expect("the source is still there"),
        fx.image
    );
    let (_, asset_id) = sole_asset_on_disk(&fx.library);
    let ws = Workspace::open(&fx.library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    assert_eq!(
        ws.read_plaintext(&asset_id).expect("the library copy"),
        fx.image
    );
}

/// `--move --push` with no session: neither the push nor the release can reach custody, so the
/// command fails, every source is kept, and the output says so. A re-run once signed in finds
/// the source as a duplicate and releases it then.
#[test]
fn import_move_push_without_a_session_fails_and_keeps_the_source() {
    let fx = fixture();
    let out = spawn(
        &fx.home,
        &[
            "import",
            path(&fx.source),
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--move",
            "--push",
        ],
        true,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(!out.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Kept 1 source files: the server's custody could not be checked"),
        "stdout:\n{stdout}"
    );
    assert_eq!(
        std::fs::read(fx.source.join("photo.jpg")).expect("the source is still there"),
        fx.image
    );
}

/// `--stage-log` writes every stage of every file, timed and without a name, and never over a
/// file that exists.
#[test]
fn a_stage_log_times_each_stage_and_names_no_file() {
    let fx = fixture();
    let log = fx.home.join("stages.jsonl");
    let import = || {
        spawn(
            &fx.home,
            &[
                "import",
                path(&fx.source),
                "--library",
                path(&fx.library),
                "--passphrase-stdin",
                "--stage-log",
                path(&log),
            ],
            true,
        )
    };
    assert!(import().status.success());
    let text = std::fs::read_to_string(&log).expect("the log");
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("one object per line"))
        .collect();
    assert_eq!(events.first().expect("events")["stage"], "queued");
    assert_eq!(events.last().expect("events")["stage"], "done");
    assert!(events.iter().all(|e| e["at_us"].is_u64()));
    assert!(!text.contains("photo"), "no file name: {text}");

    let again = import();
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("Creating the stage log"));
    assert_eq!(std::fs::read_to_string(&log).expect("the log"), text);
}

/// The media files of `library`'s derivatives by tier, and how many manifests bundle them.
fn derivative_tiers(library: &Path) -> (usize, usize, usize) {
    let files = files_of(library);
    let having = |part: &str| {
        let name = |p: &&PathBuf| p.to_string_lossy().contains(part);
        files.iter().filter(name).count()
    };
    (
        having(".thumbnail."),
        having(".preview."),
        having(".derivatives.cbor"),
    )
}

/// With the CLI's database and the hand-off ledger unreadable, a library that is on no server gets
/// all its pictures. One that may be on a server gains what its record allows, begins no chain again,
/// and says what could not be read.
#[test]
fn previews_are_made_when_what_was_sent_cannot_be_read() {
    let fx = fixture();
    let pixels = (0..3200 * 48).flat_map(|n: u32| [(n % 251) as u8, (n / 3200 * 5) as u8, 90]);
    let photo: Vec<u8> = b"P6\n3200 48\n255\n"
        .iter()
        .copied()
        .chain(pixels)
        .collect();
    std::fs::remove_file(fx.source.join("photo.jpg")).expect("clear the source");
    std::fs::write(fx.source.join("photo.ppm"), photo).expect("write the photo");
    fx.run(
        &[
            "import",
            path(&fx.source),
            "--library",
            path(&fx.library),
            "--no-previews",
            "--passphrase-stdin",
            "--json",
        ],
        true,
    );
    let make = || -> serde_json::Value {
        let args = [
            "library",
            "previews",
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ];
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document")
    };
    let made = |report: &serde_json::Value| {
        let unread = report["sent_unread"].as_array().expect("a list").len();
        (
            count(report, "thumbnails"),
            count(report, "previews"),
            count(report, "maybe_sent"),
            unread,
        )
    };

    // Beside the database is where the ledgers are. Neither reads from here on.
    let data = fx.home.join("data").join("capsulecli");
    std::fs::create_dir_all(&data).expect("the CLI's data directory");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(data.join(format!("capsule.sqlite{suffix}")));
    }
    std::fs::write(data.join("capsule.sqlite"), [b'x'; 8192]).expect("damage the database");
    let ledgers = data.join("peer");
    let _ = std::fs::remove_dir_all(&ledgers);
    std::fs::write(&ledgers, b"no directory").expect("damage the ledgers");

    let ws = Workspace::open(&fx.library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    ws.note_published_directory(&ws.device_directory().clone())
        .expect("the library joins an account");
    drop(ws);
    assert_eq!(made(&make()), (0, 1, 0, 2), "the record names a thumbnail");

    let (month, id) = sole_asset_on_disk(&fx.library);
    let derivatives = pictures_of(&fx.library, &month);
    std::fs::remove_dir_all(&derivatives).expect("take the pictures away");
    assert_eq!(
        made(&make()),
        (1, 1, 0, 2),
        "the record is there, so its chains go on"
    );
    std::fs::remove_dir_all(&derivatives).expect("take the pictures away");
    std::fs::remove_file(month.join(format!("{}.derivatives.cbor", id.simple())))
        .expect("and the record");
    assert_eq!(made(&make()), (0, 0, 1, 2), "no chain is begun again");

    std::fs::remove_file(fx.library.join(".library/directory.seen.cbor")).expect("no account");
    assert_eq!(made(&make()), (1, 1, 0, 0), "nothing was ever sent");
}

/// An import with `--no-previews` makes the thumbnail and says that the preview is still to make; the
/// command makes it.
/// A photo with neither, as a build without its codec leaves one, gains both. A run with nothing to
/// do changes no file.
#[test]
fn the_previews_command_makes_what_an_import_left() {
    let fx = fixture();
    // Larger than a preview. A PPM is the one format that needs no encoder to write.
    let pixels = (0..3200 * 48).flat_map(|n: u32| [(n % 251) as u8, (n / 3200 * 5) as u8, 90]);
    let photo: Vec<u8> = b"P6\n3200 48\n255\n"
        .iter()
        .copied()
        .chain(pixels)
        .collect();
    std::fs::remove_file(fx.source.join("photo.jpg")).expect("clear the source");
    std::fs::write(fx.source.join("photo.ppm"), photo).expect("write the photo");
    let report: serde_json::Value = serde_json::from_str(&fx.run(
        &[
            "import",
            path(&fx.source),
            "--library",
            path(&fx.library),
            "--no-previews",
            "--passphrase-stdin",
            "--json",
        ],
        true,
    ))
    .expect("the import report");
    assert_eq!(count(&report, "previews_to_make"), 1);
    assert_eq!(report["outcomes"][0]["preview_to_make"], true);
    let (thumbnails, previews, bundles) = derivative_tiers(&fx.library);
    assert!(thumbnails > 0 && previews == 0 && bundles == 1);

    let make = || -> serde_json::Value {
        let args = [
            "library",
            "previews",
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ];
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document")
    };
    let made = make();
    assert_eq!(
        (count(&made, "thumbnails"), count(&made, "previews")),
        (0, 1)
    );
    assert_eq!(derivative_tiers(&fx.library), (thumbnails, thumbnails, 1));

    let (bucket, asset_id) = sole_asset_on_disk(&fx.library);
    let derivatives = pictures_of(&fx.library, &bucket);
    std::fs::remove_dir_all(&derivatives).expect("take the derivatives away");
    let made = make();
    assert_eq!(
        (count(&made, "thumbnails"), count(&made, "previews")),
        (1, 1)
    );
    assert_eq!(derivative_tiers(&fx.library), (thumbnails, thumbnails, 1));

    let before = files_of(&fx.library);
    let nothing = make();
    assert_eq!(
        (count(&nothing, "made"), count(&nothing, "complete")),
        (0, 1)
    );
    assert_eq!(files_of(&fx.library), before);

    std::fs::remove_dir_all(&derivatives).expect("take the derivatives away");
    let original = bucket.join(format!("{}.ppm", asset_id.simple()));
    std::fs::write(&original, b"not what was imported").expect("damage the original");
    let failed = spawn(
        &fx.home,
        &[
            "library",
            "previews",
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ],
        true,
    );
    assert_eq!(failed.status.code(), Some(8), "part of the work failed");
    let report: serde_json::Value =
        serde_json::from_slice(&failed.stdout).expect("the report is there all the same");
    assert_eq!(report["failed"].as_array().map(Vec::len), Some(1));
}

/// Two copies of one photo in the sources are one asset, whatever they are called. The report
/// names the asset for both paths, and the plan counts the photo's bytes once.
#[test]
fn a_second_copy_in_the_sources_is_reported_as_a_duplicate_of_the_first() {
    let fx = fixture();
    let backup = fx.source.join("backup");
    std::fs::create_dir(&backup).expect("create the backup folder");
    std::fs::write(backup.join("renamed.jpg"), &fx.image).expect("write the copy");
    let library = path(&fx.library);
    let args = ["import", path(&fx.source), "--library", library];
    let out = fx.run(
        &[&args[..], &["--passphrase-stdin", "--json"]].concat(),
        true,
    );
    let report: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");

    assert_eq!(
        (&report["files"], &report["planned"]),
        (&2.into(), &1.into())
    );
    assert_eq!(report["planned_bytes"], fx.image.len());
    assert_eq!(
        (&report["imported"], &report["duplicates"]),
        (&1.into(), &1.into())
    );
    let (_, asset_id) = sole_asset_on_disk(&fx.library);
    let mut lines: Vec<_> = report["outcomes"]
        .as_array()
        .expect("outcomes")
        .iter()
        .map(|line| {
            assert_eq!(line["asset_id"], asset_id.to_string());
            line["status"].as_str().expect("a status")
        })
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, ["duplicate", "imported"]);
}

/// An editor's file is on its photo in `capsule show --json`, in either direction, and goes to the
/// trash with it.
#[test]
fn an_editors_file_is_shown_on_its_photo_and_follows_it() {
    let fx = fixture();
    let photo = std::fs::read_dir(&fx.source).unwrap().next().unwrap();
    let mut name = photo.unwrap().path().into_os_string();
    name.push(".dop");
    let file = PathBuf::from(name);
    std::fs::write(&file, b"settings").unwrap();
    let json = |args: &[&str]| -> serde_json::Value {
        let rest = [
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ];
        serde_json::from_str(&fx.run(&[args, &rest].concat(), true)).unwrap()
    };
    let report = json(&["import", path(&fx.source)]);
    assert_eq!(report["imported"], 2);
    let dop = asset_of(&report, &file).to_string();
    let shown = json(&["show", &dop]);
    let photo = shown["attached_to"].as_str().expect("its photo").to_owned();
    assert_eq!(
        json(&["show", &photo])["attached_files"],
        serde_json::json!([{
            "asset_id": dop,
            "original_filename": file.file_name().unwrap().to_str(),
            "current": true,
        }])
    );
    json(&["stack", "trash", "--asset", &photo]);
    assert_eq!(json(&["show", &dop])["in_trash"], true);
}

/// `capsule show --json` has the dates of the source file, which an edit and a rebuild by other
/// processes keep.
#[test]
fn the_dates_of_a_file_are_shown_and_outlive_an_edit_and_a_rebuild() {
    let fx = fixture();
    let photo = fx.source.join("photo.jpg");
    let file = std::fs::File::options().write(true).open(&photo).unwrap();
    let since_epoch = std::time::Duration::from_millis(1_646_370_367_250);
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + since_epoch)
        .unwrap();
    let run = |args: &[&str]| {
        let rest = ["--library", path(&fx.library), "--passphrase-stdin"];
        fx.run(&[args, &rest].concat(), true)
    };
    run(&["import", path(&fx.source)]);
    let (_, asset) = sole_asset_on_disk(&fx.library);
    let asset = asset.to_string();
    let shown = || -> serde_json::Value {
        serde_json::from_str(&run(&["show", &asset, "--json"])).unwrap()
    };
    let imported = shown();
    assert_eq!(
        imported["source_times"]["modified"],
        "2022-03-04T05:06:07.25Z"
    );
    let taken = imported["capture_timestamp"].as_str().unwrap();
    assert!(taken.starts_with("2019-03-04"), "the camera's own: {taken}");

    run(&["label", "add", "beach", "--asset", &asset]);
    fx.run(&["library", "rebuild", path(&fx.library)], false);
    let after = shown();
    assert_eq!(after["tags_user"], serde_json::json!(["beach"]));
    assert_eq!(after["source_times"], imported["source_times"]);
}

/// A photo that does not say when it was taken goes into the month of its file, and says so. It is
/// found again later, a rebuild included, until its user dates it.
#[test]
fn a_photo_dated_by_its_file_says_so_and_is_found_later() {
    let fx = fixture();
    std::fs::remove_dir_all(&fx.source).expect("start over");
    std::fs::create_dir_all(&fx.source).expect("a source");
    let scan = fx.source.join("scan.jpg");
    std::fs::write(&scan, b"\xFF\xD8\xFF\xD9 a scan").expect("write a photo");
    let file = std::fs::File::options().write(true).open(&scan).unwrap();
    file.set_modified(
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_646_370_367),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let rest = ["--library", path(&fx.library), "--passphrase-stdin"];
        fx.run(&[args, &rest].concat(), true)
    };
    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_str(&run(&[args, &["--json"]].concat())).unwrap()
    };
    let report = json(&["import", path(&fx.source)]);
    assert_eq!(count(&report, "dated_by_filesystem"), 1);
    let (_, asset) = sole_asset_on_disk(&fx.library);
    let asset = asset.to_string();
    let month = fx.library.join("media/2022/2022-03");
    assert!(
        files_of(&month)
            .iter()
            .any(|file| file.extension().is_some_and(|e| e == "jpg"))
    );

    fx.run(&["library", "rebuild", path(&fx.library)], false);
    let shown = json(&["show", &asset]);
    assert_eq!(shown["capture_timestamp"], "2022-03-04T05:06:07Z");
    assert_eq!(shown["capture_source"], "filesystem");
    let page = run(&["show", &asset]);
    assert!(page.contains("the date of the file"), "{page}");
    let found = json(&["repair", "capture-time"]);
    assert_eq!(found["dated_by_filesystem"], serde_json::json!([asset]));

    run(&[
        "edit",
        "capture-time",
        "2001-02-03T04:05:06Z",
        "--asset",
        &asset,
    ]);
    let found = json(&["repair", "capture-time"]);
    assert_eq!(found["dated_by_filesystem"], serde_json::json!([]));
}

/// `capsule show` says what a video is from its sidecar alone, also after an edit and a rebuild by
/// other processes.
#[test]
fn the_facts_of_a_video_are_shown_and_outlive_an_edit_and_a_rebuild() {
    let fx = fixture();
    let photo = std::fs::read_dir(&fx.source).unwrap().next().unwrap();
    let photo = photo.unwrap().path();
    let clip = fx.source.join("clip.mov");
    std::fs::write(&clip, mov(*b"hvc1", 30_000, 1001, 3_004)).unwrap();
    let run = |args: &[&str]| {
        let rest = ["--library", path(&fx.library), "--passphrase-stdin"];
        fx.run(&[args, &rest].concat(), true)
    };
    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_str(&run(&[args, &["--json"]].concat())).unwrap()
    };
    let report = json(&["import", path(&fx.source)]);
    let photo = asset_of(&report, &photo).to_string();
    let clip = asset_of(&report, &clip).to_string();
    let facts = serde_json::json!({
        "codec": "hvc1",
        "frame_rate": [30_000, 1001],
        "duration_ms": 3_004,
    });
    assert_eq!(json(&["show", &clip])["video"], facts);
    assert_eq!(json(&["show", &photo])["video"], serde_json::Value::Null);

    run(&["label", "add", "beach", "--asset", &clip]);
    fx.run(&["library", "rebuild", path(&fx.library)], false);
    let after = json(&["show", &clip]);
    assert_eq!(after["tags_user"], serde_json::json!(["beach"]));
    assert_eq!(after["video"], facts);
    let page = run(&["show", &clip]);
    for line in ["hvc1", "29.97 fps", "0:03.0"] {
        assert!(page.contains(line), "{line} in {page}");
    }
}

/// A video goes into the month of the time its camera's clock showed, else of that of its container,
/// else of that of its file. `capsule show` says which, and a rebuild changes nothing of it.
#[test]
fn a_video_is_dated_by_its_container_and_a_rebuild_gives_the_same_dates() {
    let fx = fixture();
    std::fs::remove_dir_all(&fx.source).expect("start over");
    std::fs::create_dir_all(&fx.source).expect("a source");
    // 2022-03-01T05:06:07Z, which a phone also writes when it saves the video again.
    let made = 3_728_955_967;
    let videos = [
        (
            "phone.mov",
            mov_recorded(made, Some("2022-02-20T21:06:07-0800")),
            ["2022-02-20T21:06:07-08:00", "embedded", "offset_exif"],
            "2022/2022-02",
        ),
        (
            "header.mov",
            mov_recorded(made, None),
            ["2022-03-01T05:06:07Z", "container", "none"],
            "2022/2022-03",
        ),
        (
            "camera.avi",
            avi_recorded("Fri Apr 01 05:06:07 2022\n"),
            ["2022-04-01T05:06:07", "container", "floating"],
            "2022/2022-04",
        ),
        (
            "zero.mov",
            mov_recorded(0, None),
            ["2020-09-13T12:26:40Z", "filesystem", "none"],
            "2020/2020-09",
        ),
    ];
    let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for (name, bytes, ..) in &videos {
        let file = fx.source.join(name);
        std::fs::write(&file, bytes).expect("write a video");
        let file = std::fs::File::options().write(true).open(&file).unwrap();
        file.set_modified(mtime).unwrap();
    }
    let json = |args: &[&str]| -> serde_json::Value {
        let rest = [
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--json",
        ];
        serde_json::from_str(&fx.run(&[args, &rest].concat(), true)).unwrap()
    };
    let report = json(&["import", path(&fx.source)]);
    assert_eq!(count(&report, "dated_by_filesystem"), 1);
    for rebuilt in [false, true] {
        if rebuilt {
            fx.run(&["library", "rebuild", path(&fx.library)], false);
        }
        for (name, bytes, dated, month) in &videos {
            let asset = asset_of(&report, &fx.source.join(name)).to_string();
            let shown = json(&["show", &asset]);
            let offset = &shown["capture_tz"]["source"];
            let found = [
                shown["capture_timestamp"].as_str().expect("a time"),
                shown["capture_source"].as_str().expect("a source"),
                offset.as_str().unwrap_or("none"),
            ];
            assert_eq!(found, *dated, "{name}, rebuilt: {rebuilt}");
            let there = files_of(&fx.library.join("media").join(month));
            assert!(
                there
                    .iter()
                    .any(|file| std::fs::read(file).unwrap() == *bytes),
                "{name} in {month}: {there:?}"
            );
        }
    }
    // Only the one that its file dates waits for its user.
    let zero = asset_of(&report, &fx.source.join("zero.mov")).to_string();
    let found = json(&["repair", "capture-time"]);
    assert_eq!(found["dated_by_filesystem"], serde_json::json!([zero]));
}

/// The number `report` has under `name`.
fn count(report: &serde_json::Value, name: &str) -> u64 {
    let value = &report[name];
    value.as_u64().unwrap_or_else(|| panic!("{name}: {value}"))
}

/// What each file of `report` became, by path.
fn statuses(report: &serde_json::Value) -> BTreeMap<String, String> {
    let text = |value: &serde_json::Value| value.as_str().expect("text").to_owned();
    let lines = report["outcomes"].as_array().expect("outcomes");
    lines
        .iter()
        .map(|line| (text(&line["path"]), text(&line["status"])))
        .collect()
}

/// Every file below `library`, but for the lock and the catalog's journal, which come and go.
fn files_of(library: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut folders = vec![library.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("read a folder of the library") {
            let path = entry.expect("an entry").path();
            let name = path.to_string_lossy().into_owned();
            if path.is_dir() {
                folders.push(path);
            } else if !["-wal", "-shm", ".lock"]
                .iter()
                .any(|end| name.ends_with(end))
            {
                found.insert(path);
            }
        }
    }
    found
}

/// A dry run adds nothing to the library, and the import of the same sources with the same flags
/// then does what it said, file by file and count by count. What `--exclude` left out is in the
/// record of the import.
#[cfg(unix)]
#[test]
fn a_dry_run_and_the_import_agree_on_every_count() {
    let fx = fixture();
    let heic = b"\0\0\0\x18ftypheic\0\0\0\0heicmif1\0\0\0\x0Cmeta\0\0\0\0";
    for (name, bytes) in [
        ("copies/renamed.jpg", &fx.image[..]),
        ("phone/IMG_1.HEIC", heic),
        ("phone/IMG_1.MOV", b"the clip"),
        ("phone/clip.mp4", b"a video"),
        ("raw/a.ARW", b"a raw"),
        ("raw/a.JPG", b"not really a jpeg"),
        ("raw/a.xmp", b"<x/>"),
        ("papers/scan.pdf", b"%PDF-1.4"),
        ("papers/@eaDir/scan.pdf/thumb.jpg", b"a thumbnail"),
        ("papers/empty", b""),
        ("papers/cut.png", b""),
    ] {
        let path = fx.source.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
        std::fs::write(path, bytes).expect("write a source");
    }
    std::os::unix::fs::symlink(&fx.home, fx.source.join("link")).expect("link a folder");
    std::os::unix::fs::symlink("nothing", fx.source.join("broken.jpg")).expect("link");
    let run = |dry: &[&str]| {
        let mut args = vec!["import", path(&fx.source), "--library"];
        args.extend([path(&fx.library), "--passphrase-stdin", "--json"]);
        args.extend(["--exclude", "*.mov", "--exclude", "@eaDir"]);
        args.extend(dry);
        let out = spawn(&fx.home, &args, true);
        // The link that leads nowhere makes both runs partial.
        assert_eq!(out.status.code(), Some(8));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("one JSON document")
    };

    let before = files_of(&fx.library);
    let dry = run(&["--dry-run"]);
    assert_eq!(
        files_of(&fx.library),
        before,
        "a dry run added or removed a file"
    );
    let done = run(&[]);

    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["read_apart_from_import"], true);
    assert_eq!(count(&dry, "would_import"), count(&done, "imported"));
    for name in [
        "candidates",
        "files",
        "planned",
        "planned_bytes",
        "duplicates",
        "duplicates_in_trash",
        "errors",
        "empty",
        "beside_empty",
        "other_empty",
        "damaged",
        "beside_damaged",
        "sidecars_without_pair",
        "excluded",
        "links_not_followed",
        "derivatives_deferred",
        "unrecognised",
    ] {
        assert_eq!(count(&dry, name), count(&done, name), "{name}");
    }
    assert_eq!((count(&dry, "duplicates"), count(&dry, "errors")), (1, 1));
    let empty = ["empty", "beside_empty", "other_empty"].map(|name| count(&dry, name));
    assert_eq!(empty, [1, 0, 1]);
    assert_eq!(
        (count(&dry, "excluded"), count(&dry, "links_not_followed")),
        (2, 1)
    );
    assert_eq!(
        count(&dry, "derivatives_deferred"),
        2,
        "the HEIC and the video"
    );
    assert_eq!(count(&dry, "unrecognised"), 1, "the document");
    let foretold: BTreeMap<String, String> = statuses(&dry)
        .into_iter()
        .map(|(path, status)| (path, status.replace("would_import", "imported")))
        .collect();
    assert_eq!(foretold, statuses(&done));

    // The tallies add up to the totals, and the bytes to what the library now holds.
    for tallies in ["by_extension", "by_folder"] {
        let tallies = dry[tallies].as_array().expect("tallies");
        let sum = |name: &str| tallies.iter().map(|t| count(t, name)).sum::<u64>();
        assert_eq!(sum("files"), count(&done, "imported"));
        assert_eq!(sum("bytes"), count(&done, "planned_bytes"));
    }

    // What a file is said to be dated by is what its asset then is, in the report and signed.
    let ws = Workspace::open(&fx.library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    let mut by_file = 0;
    for (said, line) in dry["outcomes"]
        .as_array()
        .expect("outcomes")
        .iter()
        .zip(done["outcomes"].as_array().expect("outcomes"))
    {
        assert_eq!(said["path"], line["path"]);
        if line["status"] == "imported" {
            let id = line["asset_id"].as_str().expect("an asset").parse();
            let asset = ws.asset(&id.expect("an asset id")).expect("the asset");
            let own = asset.sidecar.capture_timestamp.starts_with("2019-03-04");
            let source = if own { "embedded" } else { "filesystem" };
            let signed = asset.sidecar.capture_source.expect("recorded");
            assert_eq!(signed.as_str(), source);
            // The date of a file attached to a photo dates no photo, so neither report has it.
            let attached = asset.sidecar.photo().is_some();
            let told = (!attached).then_some(source);
            assert_eq!(said["capture_source"].as_str(), told, "{}", line["path"]);
            assert_eq!(line["capture_source"], said["capture_source"]);
            by_file += u64::from(told == Some("filesystem"));
        }
    }
    assert!(by_file > 0);
    for report in [&dry, &done] {
        assert_eq!(count(report, "dated_by_filesystem"), by_file);
        assert_eq!(count(report, "undated"), 0);
    }
    drop(ws);

    let list = ["imports", "list", "--library", path(&fx.library)];
    let runs = fx.run(
        &[&list[..], &["--passphrase-stdin", "--json"]].concat(),
        true,
    );
    let runs: serde_json::Value = serde_json::from_str(&runs).expect("one JSON document");
    assert_eq!(
        runs["runs"].as_array().expect("runs").len(),
        1,
        "a dry run is no run"
    );
    assert_eq!(runs["runs"][0]["counts"]["excluded"], 2);
    assert_eq!(runs["runs"][0]["counts"]["link_not_followed"], 1);

    let again = run(&["--dry-run"]);
    assert_eq!(count(&again, "would_import"), 0);
    assert_eq!(
        count(&again, "duplicates"),
        count(&done, "imported") + count(&done, "duplicates")
    );
}

/// `"$DIR//sub"`, which `"$DIR/sub"` gives where `DIR` ends in a `/`, and `"$DIR/./sub"` leave out
/// what the plain path does.
#[cfg(unix)]
#[test]
fn an_absolute_exclude_pattern_is_matched_however_its_path_is_written() {
    let fx = fixture();
    let files: [(&str, &[u8]); 2] = [("sub/a.jpg", &fx.image), ("sub/deep/b.jpg", &fx.image)];
    write_files(&fx.source, &files);
    let source = path(&fx.source);
    for pattern in [
        format!("{source}/sub"),
        format!("{source}//sub"),
        format!("{source}/./sub"),
    ] {
        let args = ["import", source, "--library", path(&fx.library)];
        let flags = ["--passphrase-stdin", "--json", "--dry-run", "--exclude"];
        let out = fx.run(&[&args[..], &flags[..], &[&pattern]].concat(), true);
        let report: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");
        assert_eq!(count(&report, "excluded"), 2, "{pattern}");
        assert_eq!(count(&report, "would_import"), 1, "{pattern}");
    }
}

/// The same for a pattern below the source. One with a `..` part is refused by name, so that it does
/// not match nothing and import what it was to leave out.
#[test]
fn a_relative_exclude_pattern_is_matched_however_it_is_written_or_refused() {
    let fx = fixture();
    let files: [(&str, &[u8]); 2] = [("sub/raw/a.jpg", &fx.image), ("sub/b.jpg", &fx.image)];
    write_files(&fx.source, &files);
    let args = ["import", path(&fx.source), "--library", path(&fx.library)];
    let flags = ["--passphrase-stdin", "--json", "--dry-run", "--exclude"];
    for pattern in ["sub/raw", "sub//raw", "sub/./raw", ".//sub/raw//"] {
        let out = fx.run(&[&args[..], &flags[..], &[pattern]].concat(), true);
        let report: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");
        assert_eq!(count(&report, "excluded"), 1, "{pattern}");
        assert_eq!(count(&report, "would_import"), 1, "{pattern}");
    }

    let refused = [&args[..], &flags[..], &["sub/x/../raw"]].concat();
    // No passphrase is given: the refusal comes before it is asked for.
    let out = spawn(&fx.home, &refused, false);
    assert_eq!(out.status.code(), Some(2));
    let said = String::from_utf8_lossy(&out.stderr) + String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("sub/x/../raw"), "{said}");
}

/// Write each of `files` below `root`, with the folders it needs.
fn write_files(root: &Path, files: &[(&str, &[u8])]) {
    for (name, bytes) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("create a folder");
        std::fs::write(path, bytes).expect("write a source");
    }
}

/// Every album and photo of a library, read by opening it anew.
fn reopened(fx: &Fixture) -> Workspace {
    Workspace::open(&fx.library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open")
}

/// The asset the file at `path` became or is a duplicate of, by the report of an import.
fn asset_of(report: &serde_json::Value, path: &Path) -> Uuid {
    let lines = report["outcomes"].as_array().expect("outcomes");
    let line = lines
        .iter()
        .find(|line| line["path"] == path.to_str().expect("text"))
        .unwrap_or_else(|| panic!("{} is not in {report}", path.display()));
    let id = line["asset_id"].as_str().expect("an asset");
    id.parse().expect("an asset id")
}

/// What a user wrote on a photo, or corrected, as an export carries it.
#[derive(Debug, PartialEq)]
struct Written {
    caption: Option<String>,
    labels: BTreeSet<String>,
    rating: Option<u8>,
    taken_imported: String,
    taken: String,
    place: Option<(f64, f64)>,
    /// Whether the user corrected the time, and the place.
    corrected: (bool, bool),
    regions: Vec<(RegionShape, BTreeSet<String>)>,
    /// Its kind, and whether the photo stands for it.
    stack: Option<(StackType, bool)>,
}

/// [`Written`] of every photo in the library of `fx`, by the digest of its original.
fn written(fx: &Fixture) -> BTreeMap<String, Written> {
    let ws = reopened(fx);
    let of = |id: &Uuid| {
        let sidecar = &ws.asset(id).expect("an asset").sidecar;
        let stack = sidecar.stack_membership.get().and_then(Option::as_ref);
        let written = Written {
            caption: sidecar.caption.get().cloned(),
            labels: sidecar.tags_user.value(),
            rating: sidecar.rating.get().copied(),
            taken_imported: sidecar.capture_timestamp.clone(),
            taken: sidecar.effective_capture_timestamp().to_owned(),
            place: sidecar.effective_gps().map(|gps| (gps.lat, gps.lon)),
            corrected: (
                sidecar.capture_timestamp_user.get().is_some(),
                sidecar.gps_user.get().is_some(),
            ),
            regions: sidecar
                .regions
                .values()
                .filter_map(live_region)
                .map(|region| (region.shape, region.labels.value()))
                .collect(),
            stack: stack.map(|of| (of.stack_type, of.role == StackRole::Primary)),
        };
        (sidecar.hash.to_string(), written)
    };
    ws.asset_ids().iter().map(of).collect()
}

/// The way out of one account and into another: an export of a whole library, imported into a new
/// one, brings each photo with what the user wrote on it and what they corrected, and not one of
/// the export's own files. A sidecar whose photo is gone is reported.
#[test]
fn an_export_imported_into_another_library_brings_its_metadata() {
    let old = fixture();
    // The bytes after the end of the image make it another photo with the same time and place.
    let untouched = [&old.image[..], b"untouched"].concat();
    let more: [(&str, &[u8]); 5] = [
        ("untouched.jpg", &untouched),
        ("1.jpg", b"first of a burst"),
        ("2.jpg", b"second of a burst"),
        ("clip.mp4", b"a clip"),
        ("gone.jpg", b"lost on the way"),
    ];
    write_files(&old.source, &more);
    let import = |fx: &Fixture, from: &Path, extra: &[&str]| -> serde_json::Value {
        let mut args = vec!["import", path(from), "--library", path(&fx.library)];
        args.extend(["--passphrase-stdin", "--json"]);
        args.extend(extra);
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document")
    };
    let first = import(&old, &old.source, &[]);
    let id = |name: &str| asset_of(&first, &old.source.join(name));
    {
        let mut ws = reopened(&old);
        let photo = id("photo.jpg");
        ws.set_caption(&photo, "Dinner <&> \"wine\"\nin the \u{e9}t\u{e9}")
            .expect("a caption");
        ws.set_rating(&photo, 4).expect("a rating");
        ws.tag_add(&photo, "Family").expect("a label");
        ws.tag_add(&photo, "caf\u{e9}").expect("a label");
        let corrected: Timestamp = "2019-03-02T01:00:00Z".parse().expect("a time");
        ws.set_capture_timestamp(&photo, corrected)
            .expect("a corrected time");
        ws.set_location(&photo, -33.856_784, 151.215_297, GpsDatum::Wgs84)
            .expect("a corrected place");
        let shape = RegionShape::Rect {
            x: 0.1,
            y: 0.2,
            w: 0.3,
            h: 0.4,
        };
        let region = ws.add_region(&photo, shape).expect("a region");
        ws.add_region_label(&photo, &region, "Alice")
            .expect("a label of the region");
        ws.set_rating(&id("clip.mp4"), 0).expect("no stars");
        ws.set_caption(&id("gone.jpg"), "Gone").expect("a caption");
        let stack_id = Uuid::now_v7();
        for (name, role) in [("1.jpg", StackRole::Member), ("2.jpg", StackRole::Primary)] {
            let membership = StackMembership {
                stack_id,
                stack_type: StackType::Burst,
                role,
                member_index: None,
                unknown: Default::default(),
            };
            ws.set_stack_membership(&id(name), Some(membership))
                .expect("a stack");
        }
    }
    let out = old.home.join("leaving");
    let mut args = vec!["export", "run", "--library", path(&old.library)];
    args.extend(["--out", path(&out), "--preset", "archive"]);
    args.extend(["--container", "folder", "--passphrase-stdin"]);
    old.run(&args, true);
    let exported = files_of(&out);
    assert_eq!(exported.len(), 6 * 3 + 2, "{exported:?}");
    let gone = exported.iter().find(|file| file.ends_with("gone.jpg"));
    let gone = gone.unwrap_or_else(|| panic!("the photo is not in {exported:?}"));
    std::fs::remove_file(gone).expect("lose a photo");

    let new = fixture();
    let dry = import(&new, &out, &["--dry-run"]);
    let done = import(&new, &out, &[]);

    for name in ["would_import", "imported"] {
        let report = if name == "imported" { &done } else { &dry };
        assert_eq!(count(report, name), 5, "{report}");
        assert_eq!(count(report, "sidecars_without_pair"), 2, "{report}");
    }
    // The date of a file is no better known after an export than before it.
    for report in [&dry, &done] {
        let stand_ins = ["undated", "dated_by_filesystem"].map(|name| count(report, name));
        assert_eq!(stand_ins, [0, 3], "the clip and the burst");
    }
    let told: BTreeMap<String, String> = statuses(&done)
        .into_iter()
        .filter(|(_, status)| status != "imported")
        .collect();
    let mut left = [gone.with_extension("jpg.json"), gone.with_extension("xmp")]
        .map(|file| path(&file).to_owned());
    left.sort();
    assert_eq!(told.keys().cloned().collect::<Vec<_>>(), left, "{done}");
    assert!(told.values().all(|status| status == "sidecar_without_pair"));

    let mut expected = written(&old);
    let lost = expected.remove(&hash::hash_bytes(b"lost on the way").to_string());
    assert_eq!(lost.expect("it was there").caption.as_deref(), Some("Gone"));
    let photo = &expected[&hash::hash_bytes(&old.image).to_string()];
    assert_eq!(photo.taken, "2019-03-02T01:00:00Z");
    assert_ne!(photo.taken, photo.taken_imported);
    assert_eq!(photo.regions.len(), 1);
    assert_eq!(photo.corrected, (true, true));
    let untouched = &expected[&hash::hash_bytes(&untouched).to_string()];
    assert!(untouched.place.is_some(), "the file has a place");
    assert_eq!(untouched.corrected, (false, false));
    assert_eq!(written(&new), expected);
}

/// Two photos whose XMP sidecars are the same bytes are two stacks with a sidecar each, and are again
/// after an export and an import: neither goes behind the other, and neither loses its sidecar.
#[test]
fn two_exported_stacks_with_equal_sidecars_stay_two() {
    let old = fixture();
    let files: [(&str, &[u8]); 6] = [
        ("a/1.jpg", b"jpeg of the first"),
        ("a/1.arw", b"raw of the first"),
        ("a/1.xmp", b"<x:xmpmeta/>"),
        ("b/2.jpg", b"jpeg of the second"),
        ("b/2.arw", b"raw of the second"),
        ("b/2.xmp", b"<x:xmpmeta/>"),
    ];
    write_files(&old.source, &files);
    let import = |fx: &Fixture, from: &Path| {
        let mut args = vec!["import", path(from), "--library", path(&fx.library)];
        args.extend(["--passphrase-stdin", "--json"]);
        let report = serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
        assert_eq!(count(&report, "imported"), 7, "{report}");
    };
    // The files of each stack and those attached to them, the one that stands for it first.
    let stacks = |fx: &Fixture| {
        let ws = reopened(fx);
        let mut stacks: BTreeMap<Uuid, Vec<(bool, String)>> = BTreeMap::new();
        for id in ws.asset_ids() {
            let sidecar = &ws.asset(&id).expect("an asset").sidecar;
            let photo = ws.photo_of(&id);
            let shown = &ws.asset(&photo.unwrap_or(id)).expect("an asset").sidecar;
            if let Some(of) = shown.stack_membership.get().and_then(Option::as_ref) {
                let behind = photo.is_some() || of.role != StackRole::Primary;
                let member = (behind, sidecar.hash.to_string());
                stacks.entry(of.stack_id).or_default().push(member);
            }
        }
        for members in stacks.values_mut() {
            members.sort();
        }
        stacks.into_values().collect::<BTreeSet<_>>()
    };
    import(&old, &old.source);
    let before = stacks(&old);
    assert_eq!(before.iter().map(Vec::len).collect::<Vec<_>>(), [3, 3]);
    let out = old.home.join("leaving");
    let mut args = vec!["export", "run", "--library", path(&old.library)];
    args.extend(["--out", path(&out), "--preset", "archive"]);
    args.extend(["--container", "folder", "--passphrase-stdin"]);
    old.run(&args, true);

    let new = fixture();
    import(&new, &out);

    assert_eq!(stacks(&new), before);
}

/// `--folders-as-albums` puts each file into the album of the top folder it is under: one the
/// library has, or one it makes once, also for two folders of one name. A loose file goes to the
/// default album. A photo in two folders is one asset, in the album of the first. `--flag` marks
/// what is new and nothing else. The dry run says all of it first, and a second run changes nothing.
#[test]
fn folders_become_albums_and_only_what_is_new_is_flagged() {
    let fx = fixture();
    fx.import();
    let (_, held) = sole_asset_on_disk(&fx.library);
    let norway = {
        let mut ws = reopened(&fx);
        ws.create_album("Norway").expect("an album")
    };
    let photos = fx.home.join("photos");
    let more = fx.home.join("more");
    write_files(
        &photos,
        &[
            ("Norway/1.jpg", b"one"),
            ("Norway/raw/deep/2.jpg", b"two"),
            ("Norway/held.jpg", &fx.image),
            ("Trip/3.jpg", b"three"),
            ("Trip/3.arw", b"three raw"),
            ("loose.jpg", b"loose"),
        ],
    );
    write_files(&more, &[("Trip/4.jpg", b"four"), ("Twice/1.jpg", b"one")]);
    // The newest file is planned first, so the copy in `Norway` is the one imported.
    let file = std::fs::File::options()
        .write(true)
        .open(photos.join("Norway/1.jpg"))
        .expect("open a source");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    file.set_modified(later).expect("set the time");
    let run = |extra: &[&str]| -> serde_json::Value {
        let mut args = vec!["import", path(&photos), path(&more)];
        args.extend(["--library", path(&fx.library), "--passphrase-stdin"]);
        args.extend(["--folders-as-albums", "--flag", "pick", "--json"]);
        args.extend(extra);
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document")
    };

    let dry = run(&["--dry-run"]);
    assert_eq!(dry["flag"], "pick");
    assert_eq!(reopened(&fx).albums().len(), 2, "a dry run makes no album");
    let done = run(&[]);

    assert_eq!(
        (count(&done, "imported"), count(&done, "duplicates")),
        (6, 2)
    );
    let ws = reopened(&fx);
    let named = |name: &str| -> Uuid {
        let albums = ws.albums();
        let mut ids = albums.iter().filter(|(_, held)| held == name);
        let (id, _) = ids.next().unwrap_or_else(|| panic!("no album {name}"));
        assert!(ids.next().is_none(), "two albums named {name}");
        *id
    };
    assert_eq!(named("Norway"), norway);
    assert_eq!(ws.albums().len(), 3, "nothing went into `Twice`");
    for (file, album) in [
        (photos.join("Norway/1.jpg"), norway),
        (photos.join("Norway/raw/deep/2.jpg"), norway),
        (photos.join("Trip/3.jpg"), named("Trip")),
        (photos.join("Trip/3.arw"), named("Trip")),
        (more.join("Trip/4.jpg"), named("Trip")),
        (photos.join("loose.jpg"), fx.album),
    ] {
        let id = asset_of(&done, &file);
        let asset = ws.asset(&id).expect("the asset");
        assert_eq!(asset.album_id, album, "{}", file.display());
        assert_eq!(ws.cull_flag(&id), CullFlag::Pick, "{}", file.display());
    }
    let first = asset_of(&done, &photos.join("Norway/1.jpg"));
    assert_eq!(asset_of(&done, &more.join("Twice/1.jpg")), first);
    assert_eq!(asset_of(&done, &photos.join("Norway/held.jpg")), held);
    assert_eq!(ws.cull_flag(&held), CullFlag::Neutral);
    assert_eq!(ws.asset(&held).expect("held").album_id, fx.album);

    // Folder by folder, the dry run said what the import did, but for the id of the new album.
    let folders = |report: &serde_json::Value| -> Vec<(Option<String>, String, bool, u64)> {
        let lines = report["folder_albums"]["folders"].as_array();
        let line = |line: &serde_json::Value| {
            (
                line["folder"].as_str().map(str::to_owned),
                line["album"].as_str().expect("a name").to_owned(),
                line["new"].as_bool().expect("new"),
                count(line, "files"),
            )
        };
        lines.expect("folders").iter().map(line).collect()
    };
    let at = |folder: PathBuf| Some(path(&folder).to_owned());
    let expected = [
        (at(more.join("Trip")), "Trip".to_owned(), true, 1),
        (at(more.join("Twice")), "Twice".to_owned(), false, 0),
        (at(photos.join("Norway")), "Norway".to_owned(), false, 2),
        (at(photos.join("Trip")), "Trip".to_owned(), true, 2),
        (None, "Imports".to_owned(), false, 1),
    ];
    assert_eq!(folders(&dry), expected);
    assert_eq!(folders(&done), expected);
    for report in [&dry, &done] {
        let albums = &report["folder_albums"];
        assert_eq!(count(albums, "in_other_album"), 2, "{albums}");
        assert_eq!(albums["folders"][2]["album_id"], norway.to_string());
    }
    drop(ws);

    let again = run(&[]);
    assert_eq!(
        (count(&again, "imported"), count(&again, "duplicates")),
        (0, 8)
    );
    let ws = reopened(&fx);
    assert_eq!(ws.albums().len(), 3);
    assert_eq!(ws.assets_by_cull(CullFlag::Pick).len(), 6);
}

/// A folder, its album, the album's id, whether that is new, and how many files go in.
type FolderLine = (Option<String>, String, Option<String>, bool, u64);

/// What `folder_albums` of a report says of each folder.
fn folder_lines(report: &serde_json::Value) -> Vec<FolderLine> {
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    let lines = report["folder_albums"]["folders"].as_array();
    lines
        .expect("folders")
        .iter()
        .map(|line| {
            (
                text(&line["folder"]),
                text(&line["album"]).expect("a name"),
                text(&line["album_id"]),
                line["new"].as_bool().expect("new"),
                count(line, "files"),
            )
        })
        .collect()
}

/// Files in no folder go into the album `--album` picks, and a folder keeps its own, in the import
/// and in the dry run before it.
#[test]
fn loose_files_go_to_the_picked_album_and_folders_to_their_own() {
    let fx = fixture();
    let (picked, norway) = {
        let mut ws = reopened(&fx);
        let mut album = |name: &str| ws.create_album(name).expect("an album");
        (album("Picked"), album("Norway"))
    };
    let photos = fx.home.join("photos");
    write_files(
        &photos,
        &[
            ("Norway/1.jpg", b"one"),
            ("Trip/2.jpg", b"two"),
            ("loose.jpg", b"loose"),
        ],
    );
    let picked_id = picked.to_string();
    let run = |extra: &[&str]| -> serde_json::Value {
        let mut args = vec!["import", path(&photos), "--library", path(&fx.library)];
        args.extend(["--passphrase-stdin", "--folders-as-albums"]);
        args.extend(["--album", &picked_id, "--json"]);
        args.extend(extra);
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document")
    };

    let dry = run(&["--dry-run"]);
    let done = run(&[]);

    let ws = reopened(&fx);
    let album_of = |name: &str| {
        let id = asset_of(&done, &photos.join(name));
        ws.asset(&id).expect("the asset").album_id
    };
    assert_eq!(album_of("loose.jpg"), picked);
    assert_eq!(album_of("Norway/1.jpg"), norway);
    let trip = album_of("Trip/2.jpg");
    assert_eq!(ws.album_name(&trip), Some("Trip"));

    let expected = |trip: Option<Uuid>| {
        let at = |folder: &str| Some(path(&photos.join(folder)).to_owned());
        let id = |album: Uuid| Some(album.to_string());
        [
            (at("Norway"), "Norway".to_owned(), id(norway), false, 1),
            (at("Trip"), "Trip".to_owned(), trip.and_then(id), true, 1),
            (None, "Picked".to_owned(), id(picked), false, 1),
        ]
    };
    assert_eq!(folder_lines(&dry), expected(None));
    assert_eq!(folder_lines(&done), expected(Some(trip)));
}

/// A folder named like the default album goes into it, also in a library that has no account yet,
/// and the dry run says so. It cannot know that album's id, and gives none.
#[test]
fn a_folder_named_like_the_default_album_is_not_new_in_an_unused_library() {
    let fx = fixture();
    let library = fx.home.join("unused");
    fx.run(&["library", "init", path(&library)], false);
    let photos = fx.home.join("photos");
    write_files(
        &photos,
        &[
            ("Imports/1.jpg", b"one"),
            ("Trip/2.jpg", b"two"),
            ("loose.jpg", b"one"),
        ],
    );
    let args = ["import", path(&photos), "--library", path(&library)];
    let args = [&args[..], &["--folders-as-albums", "--json"]].concat();
    let dry = fx.run(&[&args[..], &["--dry-run"]].concat(), false);
    let dry: serde_json::Value = serde_json::from_str(&dry).expect("one JSON document");
    let done = fx.run(&[&args[..], &["--passphrase-stdin"]].concat(), true);
    let done: serde_json::Value = serde_json::from_str(&done).expect("one JSON document");

    let without_id = |report: &serde_json::Value| -> Vec<_> {
        let lines = folder_lines(report).into_iter();
        lines
            .map(|(folder, album, _, new, files)| (folder, album, new, files))
            .collect()
    };
    assert_eq!(without_id(&dry), without_id(&done));
    let imports = &folder_lines(&dry)[0];
    assert_eq!((imports.1.as_str(), imports.3), ("Imports", false));
    assert!(folder_lines(&dry).iter().all(|line| line.2.is_none()));
    // The loose copy and the one in `Imports` are in one album.
    for report in [&dry, &done] {
        assert_eq!(count(&report["folder_albums"], "in_other_album"), 0);
    }
    let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    let mut names: Vec<String> = ws.albums().into_iter().map(|(_, name)| name).collect();
    names.sort();
    assert_eq!(names, ["Imports", "Trip"]);
}

/// A RAW and its JPEG that lie apart under one folder, and together in an older copy, are shown as
/// one photo, as they are without the option.
#[test]
fn a_pair_apart_under_one_folder_is_one_stack_with_and_without_the_option() {
    for option in [&["--folders-as-albums"][..], &[]] {
        let fx = fixture();
        let photos = fx.home.join("photos");
        write_files(
            &photos,
            &[
                ("x/raw/1.arw", b"the raw"),
                ("x/jpg/1.jpg", b"the jpeg"),
                ("y/1.arw", b"the raw"),
                ("y/1.jpg", b"the jpeg"),
            ],
        );
        for name in ["y/1.arw", "y/1.jpg"] {
            let file = std::fs::File::options().write(true).open(photos.join(name));
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000);
            file.expect("a source").set_modified(old).expect("date it");
        }
        let args = ["import", path(&photos), "--library", path(&fx.library)];
        let args = [&args[..], &["--passphrase-stdin", "--json"], option].concat();
        let done: serde_json::Value =
            serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
        let ws = reopened(&fx);
        let assets = ["x/raw/1.arw", "x/jpg/1.jpg"].map(|name| {
            let id = asset_of(&done, &photos.join(name));
            ws.asset(&id).expect("the asset")
        });
        assert_eq!(assets[0].album_id, assets[1].album_id);
        let stacks = assets.map(|asset| {
            let stack = asset.sidecar.stack_membership.get();
            stack.and_then(Option::as_ref).map(|stack| stack.stack_id)
        });
        assert!(stacks[0].is_some(), "{option:?}");
        assert_eq!(stacks[0], stacks[1], "{option:?}");
    }
}

/// Where two albums have a folder's name, nothing says which is meant: the import and the dry run
/// refuse, name both, and import nothing, the files of other folders included.
#[test]
fn a_folder_that_fits_two_albums_stops_the_import() {
    let fx = fixture();
    let twins = {
        let mut ws = reopened(&fx);
        ["Trip", "Trip"].map(|name| ws.create_album(name).expect("an album"))
    };
    write_files(&fx.source, &[("Trip/1.jpg", b"one"), ("Other/2.jpg", b"2")]);
    let args = ["import", path(&fx.source), "--library", path(&fx.library)];
    let asked = ["--passphrase-stdin", "--folders-as-albums", "--json"];
    for dry in [&["--dry-run"][..], &[]] {
        let out = spawn(&fx.home, &[&args[..], &asked, dry].concat(), true);
        assert_eq!(out.status.code(), Some(2), "{dry:?}");
        assert!(out.stdout.is_empty(), "{dry:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for album in twins {
            assert!(stderr.contains(&album.to_string()), "{dry:?}: {stderr}");
        }
    }
    let ws = reopened(&fx);
    assert!(ws.asset_ids().is_empty());
    assert_eq!(ws.albums().len(), 3, "the default album and the two");
}

/// An import that is killed part way and run again ends with one album for the folder and every
/// photo in it flagged.
#[test]
fn an_import_of_folders_that_is_killed_is_finished_by_the_next() {
    const FILES: usize = 150;
    let fx = fixture();
    let photos = fx.home.join("photos");
    let bytes: Vec<String> = (0..FILES).map(|at| format!("photo {at}")).collect();
    let names: Vec<String> = (0..FILES).map(|at| format!("Trip/{at}.jpg")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .zip(&bytes)
        .map(|(name, bytes)| (name.as_str(), bytes.as_bytes()))
        .collect();
    write_files(&photos, &files);
    let mut args = vec!["import", path(&photos), "--library", path(&fx.library)];
    args.extend(["--passphrase-stdin", "--folders-as-albums"]);
    args.extend(["--flag", "pick", "--json"]);

    let log = fx.home.join("stages.jsonl");
    let cut = [&args[..], &["--stage-log", path(&log)]].concat();
    let mut child = start(&fx.home, &cut, true);
    until_a_file_is_imported(&log);
    child.kill().expect("kill the import");
    child.wait().expect("the import ends");

    let done: serde_json::Value =
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
    let (imported, before) = (count(&done, "imported"), count(&done, "duplicates"));
    assert!(imported > 0 && before > 0, "cut after {before} files");
    assert_eq!(imported + before, FILES as u64);
    assert_eq!(count(&done["folder_albums"], "in_other_album"), 0);

    let ws = reopened(&fx);
    let albums = ws.albums();
    let trips: Vec<Uuid> = albums
        .iter()
        .filter(|(_, name)| name == "Trip")
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(trips.len(), 1);
    let picks = ws.assets_by_cull(CullFlag::Pick);
    assert_eq!(picks.len(), FILES);
    for id in picks {
        assert_eq!(ws.asset(&id).expect("the asset").album_id, trips[0]);
    }
}

/// Return once the import that writes the stage log `log` has a file in the library.
fn until_a_file_is_imported(log: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !std::fs::read_to_string(log).is_ok_and(|stages| stages.contains("done")) {
        assert!(std::time::Instant::now() < deadline, "no file was imported");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The arguments of an import that relocates `photos`.
#[cfg(unix)]
fn relocating<'a>(fx: &'a Fixture, photos: &'a Path) -> Vec<&'a str> {
    let mut args = vec!["import", path(photos), "--library", path(&fx.library)];
    args.extend(["--passphrase-stdin", "--json", "--relocate"]);
    args
}

/// `capsule library check --content` finds nothing wrong and hashes `originals` originals.
#[cfg(unix)]
fn assert_content_is_clean(fx: &Fixture, originals: u64) {
    let args = [
        "library",
        "check",
        "--content",
        "--json",
        "--passphrase-stdin",
    ];
    let args = [&args[..], &["--library", path(&fx.library)]].concat();
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
    assert_eq!(count(&report, "originals_hashed"), originals, "{report}");
}

/// The originals become the library's own files by a rename, and what cannot be renamed stays and is
/// told of with its reason, by the dry run before and by the import alike.
#[cfg(unix)]
#[test]
fn a_relocating_import_moves_what_it_can_and_names_the_rest() {
    use std::os::unix::fs::MetadataExt as _;
    let fx = fixture();
    let photos = fx.home.join("photos");
    let files: [(&str, &[u8]); 9] = [
        ("trip/a.jpg", &fx.image),
        ("trip/._a.jpg", b"written by a Mac"),
        ("edit/.dra/project.db", b"a project"),
        ("trip/pair.arw", b"a raw"),
        ("trip/pair.jpg", b"its jpeg"),
        ("trip/pair.arw.xmp", b"<x/>"),
        ("copy.jpg", &fx.image),
        ("linked.jpg", b"two names"),
        ("old.dat", b"of no known kind"),
    ];
    write_files(&photos, &files);
    std::fs::hard_link(photos.join("linked.jpg"), fx.home.join("other.jpg")).expect("link");
    std::os::unix::fs::symlink(fx.home.join("other.jpg"), photos.join("soft.jpg")).expect("link");
    let inode = |path: &Path| std::fs::metadata(path).expect("a file").ino();
    let moved = inode(&photos.join("trip/pair.arw"));

    let run = |more: &[&str]| {
        let out = spawn(&fx.home, &[&relocating(&fx, &photos), more].concat(), true);
        assert_eq!(out.status.code(), Some(8), "files stay, so it is partial");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("one JSON document")
    };
    let before = files_of(&photos);
    let dry = spawn(
        &fx.home,
        &[&relocating(&fx, &photos)[..], &["--dry-run"]].concat(),
        true,
    );
    let dry: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("one JSON document");
    assert_eq!(files_of(&photos), before, "a dry run moves nothing");
    let done = run(&[]);
    assert_eq!(count(&done, "imported"), 5, "{done}");
    assert_eq!(count(&done, "relocated"), 5);
    assert_eq!(count(&dry, "would_import"), 5, "{dry}");
    for name in [
        "duplicates",
        "errors",
        "left_in_place",
        "planned",
        "planned_bytes",
    ] {
        assert_eq!(count(&dry, name), count(&done, name), "{name}");
    }
    assert_eq!(count(&done, "left_in_place"), 4);
    for report in [&dry, &done] {
        let left = |name: &str| {
            let at = photos.join(name).display().to_string();
            let outcomes = report["outcomes"].as_array().expect("outcomes");
            let line = outcomes.iter().find(|line| line["path"] == at.as_str());
            line.expect("its line")["left_because"].clone()
        };
        assert_eq!(left("linked.jpg"), "hard_linked");
        assert_eq!(left("soft.jpg"), "symbolic_link");
        assert_eq!(left("trip/._a.jpg"), "never_imported");
        assert_eq!(left("edit/.dra/project.db"), "never_imported");
    }
    assert_eq!(
        files_of(&photos).len(),
        5,
        "the copy, the linked file, the link, and what is never imported"
    );

    let kept = files_of(&fx.library.join("media"));
    assert!(kept.iter().any(|at| inode(at) == moved), "the same file");
    assert_content_is_clean(&fx, 5);

    let args = [
        "imports",
        "list",
        "--json",
        "--passphrase-stdin",
        "--library",
    ];
    let runs = fx.run(&[&args[..], &[path(&fx.library)]].concat(), true);
    let runs: serde_json::Value = serde_json::from_str(&runs).expect("one JSON document");
    assert_eq!(runs["runs"][0]["mode"], "relocate");
    assert_eq!(runs["runs"][0]["counts"]["imported"], 5);
    assert_eq!(runs["runs"][0]["counts"]["left_in_place"], 4);
}

/// Issue #2106, as it was met: a phone left hundreds of empty files among the good ones. None is
/// imported or called a duplicate, each is listed, counted and left, and a good copy at the same path
/// is taken in later.
#[cfg(unix)]
#[test]
fn hundreds_of_empty_files_stay_where_they_are_until_they_are_copied_again() {
    const EMPTY: u64 = 365;
    let fx = fixture();
    let photos = fx.home.join("photos");
    let endings = [
        "heic", "jpg", "mp4", "HEIC", "dng", "png", "mov", "gif", "webp",
    ];
    let name = |at: usize| format!("Camera {}/IMG_{at}.{}", at % 4, endings[at % endings.len()]);
    let empty: Vec<String> = (0..usize::try_from(EMPTY).unwrap()).map(name).collect();
    for name in &empty {
        write_files(&photos, &[(name, b"")]);
    }
    write_files(
        &photos,
        &[
            ("Camera 0/good.jpg", b"a good photo"),
            ("Camera 1/IMG_1.arw", b"the raw beside an empty file"),
            ("Camera 2/good.mp4", b"a good video"),
            ("Camera 3/again.jpg", b"a good photo"),
            // Empty on purpose.
            ("Camera 3/.nomedia", b""),
        ],
    );
    let run = |more: &[&str]| {
        let out = spawn(&fx.home, &[&relocating(&fx, &photos), more].concat(), true);
        let missing = if more.contains(&"--dry-run") { 0 } else { 8 };
        assert_eq!(out.status.code(), Some(missing), "{more:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("one JSON document")
    };
    let empty_paths: BTreeSet<String> = empty
        .iter()
        .map(|name| photos.join(name).display().to_string())
        .collect();
    let assert_told = |report: &serde_json::Value, copies: u64| {
        assert_eq!(count(report, "empty"), EMPTY);
        assert_eq!(count(report, "other_empty"), 1);
        assert_eq!(
            (count(report, "duplicates"), count(report, "errors")),
            (copies, 0)
        );
        let told = statuses(report).into_iter();
        let told: BTreeSet<String> = told
            .filter_map(|(path, status)| (status == "empty").then_some(path))
            .collect();
        assert_eq!(told, empty_paths);
    };
    let dry = run(&["--dry-run"]);
    assert_eq!(count(&dry, "would_import"), 3);
    assert_told(&dry, 1);
    let done = run(&[]);
    assert_eq!(
        (count(&done, "imported"), count(&done, "relocated")),
        (3, 3)
    );
    assert_told(&done, 1);
    let left = files_of(&photos);
    assert_eq!(left.len() as u64, EMPTY + 2, "and the second good copy");
    for name in &empty {
        assert!(left.contains(&photos.join(name)), "{name}");
    }

    // A person reads it without the lines of the files.
    let mut args = relocating(&fx, &photos);
    args.retain(|arg| *arg != "--json");
    args.push("--dry-run");
    let out = String::from_utf8(spawn(&fx.home, &args, true).stdout).expect("text");
    let (totals, attention) = out.split_once("Needs attention:").expect("it needs a look");
    assert!(attention.contains("365 are empty (0 bytes"), "{out}");
    assert!(totals.contains("  1 is a byte-for-byte copy"), "{out}");

    // One is copied from the phone again.
    write_files(&photos, &[(&empty[7], b"whole this time")]);
    let again = run(&[]);
    assert_eq!(
        (count(&again, "imported"), count(&again, "empty")),
        (1, EMPTY - 1)
    );
    assert!(!photos.join(&empty[7]).exists(), "it is in the library now");
    assert_content_is_clean(&fx, 4);
}

/// Names whose ending is that of a file Capsule keeps or writes, and names with many dots or none.
const AWKWARD_NAMES: [&str; 17] = [
    "x.cbor",
    "x.CBOR",
    "x.tmp",
    "x.new",
    "x.bin",
    "x.provenance.cbor",
    "x.metadata.bin",
    "x.sidecar.cbor",
    "holiday.old.jpg",
    "archive.tar.gz",
    "UPPER.Final.PNG",
    "README",
    ".hidden",
    "trailing.",
    "a.jpg:1 ?*",
    "Note 3. A long sentence",
    LONG_NAME,
];

/// An ending of 250 characters.
const LONG_NAME: &str = concat!(
    "a.",
    "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
    "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
    "01234567890123456789012345678901234567890123456789",
);

/// Import files of every awkward name with `mode`, then check, rebuild, edit and export the library,
/// each in its own process. Every original keeps its bytes and its name in the signed record.
fn awkward_names_come_through(mode: &[&str]) {
    let fx = fixture();
    let photos = fx.home.join("photos");
    let bytes = |name: &str| format!("the bytes of {name}").into_bytes();
    let sources: Vec<(&str, Vec<u8>)> = AWKWARD_NAMES.map(|name| (name, bytes(name))).to_vec();
    let borrowed: Vec<(&str, &[u8])> = sources.iter().map(|(n, b)| (*n, &b[..])).collect();
    write_files(&photos, &borrowed);
    let library = ["--library", path(&fx.library), "--passphrase-stdin"];

    let import = [&["import", path(&photos), "--json"], &library[..], mode].concat();
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&import, true)).expect("one JSON document");
    let all = sources.len() as u64;
    assert_eq!(count(&report, "imported"), all, "{report}");

    // Every original is under a name of one dot, and no other file is.
    let media = fx.library.join("media");
    let originals = |media: &Path| -> BTreeMap<PathBuf, Vec<u8>> {
        let has_one_dot = |path: &PathBuf| {
            let name = path.file_name().expect("a name").to_string_lossy();
            let (id, ending) = name.split_once('.').expect("an ending");
            let is_kept = (1..=16).contains(&ending.len())
                && ending
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
            assert!(
                id.len() == 32 && (is_kept || ending.contains('.')),
                "{name}"
            );
            is_kept
        };
        let files = files_of(media).into_iter().filter(has_one_dot);
        files
            .map(|path| (path.clone(), std::fs::read(path).expect("read")))
            .collect()
    };
    let imported = originals(&media);
    let expected: BTreeSet<Vec<u8>> = sources.iter().map(|(_, bytes)| bytes.clone()).collect();
    assert_eq!(imported.len(), sources.len());
    assert_eq!(
        imported.values().cloned().collect::<BTreeSet<_>>(),
        expected
    );
    let check = ["library", "check", "--content", "--json"];
    let assert_clean = || {
        let report = fx.run(&[&check[..], &library].concat(), true);
        let report: serde_json::Value = serde_json::from_str(&report).expect("JSON");
        assert_eq!(count(&report, "originals_hashed"), all, "{report}");
    };
    assert_clean();

    destroy_index(&fx.library);
    fx.run(&["library", "rebuild", path(&fx.library)], false);
    let ids: Vec<(String, String)> = {
        let ws = reopened(&fx);
        let named = |id: Uuid| {
            let sidecar = &ws.asset(&id).expect("the asset").sidecar;
            let name = sidecar.original_filename.clone().expect("its name");
            let held = std::fs::read(ws.original_path(&id).expect("its original"));
            assert_eq!(held.expect("read"), bytes(&name));
            (id.to_string(), name)
        };
        ws.asset_ids().into_iter().map(named).collect()
    };
    let names: BTreeSet<&str> = ids.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(names, BTreeSet::from(AWKWARD_NAMES));

    for (id, name) in &ids {
        let edit = ["edit", "caption", name.as_str(), "--asset", id.as_str()];
        fx.run(&[&edit[..], &library].concat(), true);
    }
    assert_eq!(originals(&media), imported, "an edit leaves the originals");
    assert_clean();

    let out = fx.home.join("exported");
    let export = [
        "export",
        "run",
        "--preset",
        "archive",
        "--container",
        "folder",
    ];
    let export = [&export[..], &["--out", path(&out)], &library].concat();
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&[&export[..], &["--json"]].concat(), true)).expect("JSON");
    let renamed: BTreeMap<&str, &str> = report["renamed"]
        .as_array()
        .expect("the renamed files")
        .iter()
        .map(|file| (file["imported"].as_str(), file["reason"].as_str()))
        .map(|(name, reason)| (name.expect("a name"), reason.expect("a reason")))
        .collect();
    let exported: BTreeMap<Vec<u8>, String> = files_of(&out)
        .into_iter()
        .map(|at| {
            let name = at.file_name().expect("a name").to_string_lossy();
            (std::fs::read(&at).expect("read a file"), name.into_owned())
        })
        .collect();
    let mut others = BTreeMap::new();
    for (name, bytes) in &sources {
        let written = exported
            .get(bytes)
            .unwrap_or_else(|| panic!("{name} is not there"));
        if let Some(reason) = renamed.get(name) {
            others.insert(*reason, *name);
        } else {
            assert_eq!(written, name);
        }
    }
    // Two names differ in case alone, and one leaves no room for its sidecars'.
    assert_eq!(renamed.len(), 2, "{renamed:?}");
    assert!(others["clash"].eq_ignore_ascii_case("x.cbor"));
    assert_eq!(others["not_held"], LONG_NAME);
}

#[test]
fn awkward_names_come_through_a_copying_import() {
    awkward_names_come_through(&[]);
}

#[test]
fn awkward_names_come_through_a_moving_import() {
    awkward_names_come_through(&["--move"]);
}

#[cfg(unix)]
#[test]
fn awkward_names_come_through_a_relocating_import() {
    awkward_names_come_through(&["--relocate"]);
}

/// The tags a file manager keeps in the file system are named by an import that copies. One that
/// relocates keeps them, since the file is the same.
#[cfg(target_os = "linux")]
#[test]
fn tags_of_the_file_system_are_named_by_a_copy_and_kept_by_a_relocation() {
    const TAGS: &str = "user.xdg.tags";
    for relocates in [false, true] {
        let fx = fixture();
        let photos = fx.home.join("photos");
        write_files(
            &photos,
            &[("tagged.jpg", b"tagged"), ("plain.jpg", b"plain")],
        );
        let tagged = photos.join("tagged.jpg");
        rustix::fs::setxattr(&tagged, TAGS, b"beach", rustix::fs::XattrFlags::empty())
            .expect("the scratch file system keeps extended attributes");
        let mut import = vec!["import", path(&photos), "--json"];
        import.extend(["--library", path(&fx.library), "--passphrase-stdin"]);
        import.extend(relocates.then_some("--relocate"));
        let report: serde_json::Value =
            serde_json::from_str(&fx.run(&import, true)).expect("one JSON document");
        assert_eq!(count(&report, "imported"), 2, "{report}");

        let lines = report["outcomes"].as_array().expect("outcomes");
        let line = lines.iter().find(|line| line["path"] == path(&tagged));
        let named = &line.expect("its line")["attributes_not_taken"];
        let original = reopened(&fx)
            .original_path(&asset_of(&report, &tagged))
            .expect("its original");
        let mut held = [0; 16];
        let held = rustix::fs::getxattr(&original, TAGS, &mut held[..]);
        if relocates {
            assert_eq!(count(&report, "attributes_not_taken"), 0, "{report}");
            assert_eq!(named, &serde_json::json!([]));
            assert_eq!(held, Ok(b"beach".len()));
        } else {
            assert_eq!(count(&report, "attributes_not_taken"), 1, "{report}");
            assert_eq!(named, &serde_json::json!([TAGS]));
            assert!(held.is_err(), "the copy has them: the report is wrong");
        }
    }
}

/// A power cut can empty the thumbnails of a recent import and leave the metadata of a photo that
/// never came in. A check says both, does not fail, and names the command that makes the thumbnails.
#[test]
fn a_check_after_a_power_cut_names_the_command_for_torn_thumbnails() {
    let fx = fixture();
    // Large enough to have a thumbnail of its own.
    let photo = capsule_e2e::fixtures::large_synthetic_jpeg();
    std::fs::write(fx.source.join("photo.jpg"), photo).expect("write a large photo");
    fx.import();
    let library = ["--library", path(&fx.library), "--passphrase-stdin"];
    let previews = [&["library", "previews"], &library[..]].concat();
    fx.run(&previews, true);
    let is_thumbnail = |file: &PathBuf| path(file).contains(".thumbnail.");
    let thumbnails: Vec<PathBuf> = files_of(&fx.library)
        .into_iter()
        .filter(is_thumbnail)
        .collect();
    assert!(!thumbnails.is_empty(), "the fixture has a thumbnail");
    for thumbnail in &thumbnails {
        std::fs::write(thumbnail, b"").expect("empty it");
    }
    let id = reopened(&fx).asset_ids()[0];
    let kept = reopened(&fx)
        .create_metadata_blob_path(&id)
        .expect("its place");
    let leftover = kept.with_file_name(format!("{}.create-metadata.bin", Uuid::now_v7().simple()));
    std::fs::create_dir_all(leftover.parent().expect("a folder")).expect("create it");
    std::fs::write(&leftover, b"sealed").expect("leave it");

    // `run` asserts the exit status, which is that of a whole library.
    let check = [&["library", "check"], &library[..]].concat();
    let said = fx.run(&check, true);
    let command = format!("capsule library previews --library {}", path(&fx.library));
    assert!(said.contains(&command), "{said}");
    assert!(said.contains(path(&leftover)), "{said}");
    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_str(&fx.run(&[args, &["--json"]].concat(), true)).expect("JSON")
    };
    let report = json(&check);
    assert_eq!(report["derivatives_to_make"]["thumbnails_torn"], 1);
    assert_eq!(
        report["harmless_leftovers"],
        serde_json::json!([path(&leftover)])
    );

    fx.run(&previews, true);
    assert_eq!(json(&check)["derivatives_to_make"]["photos"], 0);
    assert!(leftover.is_file(), "a check only names it");
}

/// A photo is known by its bytes, so one with an odd ending is still a photo with a thumbnail.
#[test]
fn a_photo_with_an_odd_ending_is_still_shown() {
    let fx = fixture();
    let photos = fx.home.join("photos");
    let named: [&str; 2] = ["a.jpg:1 ?*", "scan.0123456789abcdefg"];
    // A byte after the picture keeps the second from being a duplicate.
    let other = [&fx.image[..], b"\n"].concat();
    write_files(&photos, &[(named[0], &fx.image), (named[1], &other)]);
    let library = ["--library", path(&fx.library), "--passphrase-stdin"];
    let import = [&["import", path(&photos), "--json"], &library[..]].concat();
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&import, true)).expect("one JSON document");
    assert_eq!(count(&report, "imported"), 2, "{report}");
    for name in named {
        let at = path(&photos.join(name)).to_owned();
        let lines = report["outcomes"].as_array().expect("outcomes");
        let line = lines.iter().find(|line| line["path"] == at.as_str());
        assert_eq!(line.expect("its line")["derivatives"], "generated");
    }
    let ws = reopened(&fx);
    for id in ws.asset_ids() {
        let original = ws.original_path(&id).expect("its original");
        assert_eq!(original.extension().expect("an ending"), "bin");
        assert_eq!(
            ws.asset(&id).expect("it").sidecar.content_type,
            "image/jpeg"
        );
    }
}

/// Killed while it moves files, an import leaves each of them whole at one of its two places, and
/// the same command ends it.
#[cfg(unix)]
#[test]
fn a_relocating_import_that_is_killed_is_finished_by_the_next() {
    const FILES: u64 = 150;
    let fx = fixture();
    let photos = numbered_photos(&fx, FILES);
    let args = relocating(&fx, &photos);
    let log = fx.home.join("stages.jsonl");
    let mut child = start(
        &fx.home,
        &[&args[..], &["--stage-log", path(&log)]].concat(),
        true,
    );
    until_a_file_is_imported(&log);
    child.kill().expect("kill the import");
    child.wait().expect("the import ends");

    let mut found: Vec<Vec<u8>> = Vec::new();
    for folder in [&photos, &fx.library.join("media")] {
        let files = files_of(folder).into_iter();
        found.extend(files.map(|at| std::fs::read(at).expect("a file")));
    }
    for at in 0..FILES {
        let bytes = format!("photo {at}").into_bytes();
        assert!(found.contains(&bytes), "photo {at} is lost");
    }

    let done: serde_json::Value =
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
    let imported = count(&done, "imported");
    assert!(
        imported > 0 && imported < FILES,
        "cut before {imported} files"
    );
    assert_eq!(files_of(&photos).len(), 0);
    assert_content_is_clean(&fx, FILES);
}

/// An original that a cut import left in the library, and that cannot go back because its folder is
/// gone, is in the report of the next import, which is partial until it is back.
#[cfg(unix)]
#[test]
fn an_import_names_an_original_that_an_earlier_one_stranded() {
    let fx = fixture();
    let photos = fx.home.join("photos");
    write_files(&photos, &[("trip/a.jpg", &fx.image)]);
    let args = relocating(&fx, &photos);
    fx.run(&args, true);
    // As a kill right before the chain leaves the library.
    let ends_in = |folder: &str, ending: &str| {
        let mut files = files_of(&fx.library.join(folder)).into_iter();
        files.find(|at| at.display().to_string().ends_with(ending))
    };
    std::fs::remove_file(ends_in("media", ".provenance.cbor").expect("a chain")).expect("remove");
    let record = ends_in(".library/imports", ".jsonl").expect("a record");
    let lines = std::fs::read_to_string(&record).expect("a record");
    let cut: String = lines
        .split_inclusive('\n')
        .filter(|line| line.contains("\"run\"") || line.contains("\"importing\""))
        .collect();
    std::fs::write(&record, cut).expect("write");
    let kept = ends_in("media", ".jpg").expect("the original");
    std::fs::remove_dir(photos.join("trip")).expect("remove");

    let out = spawn(&fx.home, &args, true);
    assert_eq!(out.status.code(), Some(8), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(count(&report, "errors"), 0);
    let [stranded] = &report["stranded"].as_array().expect("a list")[..] else {
        panic!("{report}");
    };
    assert_eq!(stranded["path"], path(&photos.join("trip/a.jpg")));
    assert_eq!(stranded["library"], path(&kept));
    let error = stranded["error"].as_str().expect("why");
    assert!(error.contains("Create the folder"), "{error}");
    assert_eq!(std::fs::read(&kept).expect("whole"), fx.image);

    // A command that opens the library its own way names it too, before it asks for a session.
    let escrow = [
        "auth",
        "escrow",
        "--passphrase-stdin",
        "--library",
        path(&fx.library),
    ];
    let notice = String::from_utf8_lossy(&spawn(&fx.home, &escrow, true).stderr).into_owned();
    assert!(notice.contains(path(&kept)), "{notice}");

    std::fs::create_dir(photos.join("trip")).expect("create");
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
    assert_eq!(count(&report, "imported"), 1, "{report}");
    assert_eq!(report["stranded"], serde_json::json!([]));
    assert_content_is_clean(&fx, 1);
}

/// What cannot be relocated at all is refused before the passphrase is asked for.
#[cfg(unix)]
#[test]
fn a_source_that_holds_the_library_is_not_relocated() {
    let fx = fixture();
    let holds = fx.library.parent().expect("a folder");
    for more in [&[][..], &["--dry-run"]] {
        let args = [&relocating(&fx, holds)[..], more].concat();
        let out = spawn(&fx.home, &args, false);
        assert_eq!(out.status.code(), Some(2));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("that are apart"), "{error}");
    }
}

/// A folder with `count` files, each with bytes of its own.
#[cfg(unix)]
fn numbered_photos(fx: &Fixture, count: u64) -> PathBuf {
    let photos = fx.home.join("photos");
    for at in 0..count {
        let (name, bytes) = (format!("{at}.jpg"), format!("photo {at}"));
        write_files(&photos, &[(&name, bytes.as_bytes())]);
    }
    photos
}

/// Run the import `args`, and press Ctrl-C once a file is in the library.
#[cfg(unix)]
fn interrupted(fx: &Fixture, args: &[&str]) -> Output {
    let log = fx.home.join("stages.jsonl");
    let args = [args, &["--stage-log", path(&log)]].concat();
    let child = start(&fx.home, &args, true);
    until_a_file_is_imported(&log);
    let pid = libc::pid_t::try_from(child.id()).expect("a process id");
    // SAFETY: `pid` is a child that has not been waited for, so it names no other process.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    child.wait_with_output().expect("the import ends")
}

/// Ctrl-C during an import with `--push` skips the push too. There is no session, so a push that was
/// tried would fail and say so.
#[cfg(unix)]
#[test]
fn an_import_that_is_interrupted_does_not_push() {
    let fx = fixture();
    let photos = numbered_photos(&fx, 300);
    let mut args = vec!["import", path(&photos), "--library", path(&fx.library)];
    args.extend(["--passphrase-stdin", "--push"]);

    let out = interrupted(&fx, &args);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("Stopped with"), "stdout:\n{stdout}");
    assert_eq!(out.status.code(), Some(8), "stderr:\n{stderr}");
    assert!(!stderr.contains("Not authenticated"), "{stderr}");
}

/// Ctrl-C during an import: the run finishes the file in hand, prints its whole report, says how to
/// go on, and leaves a library that opens clean. The same command then imports the rest.
#[cfg(unix)]
#[test]
fn an_import_that_is_interrupted_reports_and_the_next_goes_on() {
    const FILES: u64 = 300;
    let fx = fixture();
    let photos = numbered_photos(&fx, FILES);
    let mut args = vec!["import", path(&photos), "--library", path(&fx.library)];
    args.extend(["--passphrase-stdin", "--json"]);

    let out = interrupted(&fx, &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(8), "stderr:\n{stderr}");
    assert!(stderr.contains("run the same command again"), "{stderr}");
    let cut: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(cut["stopped"]["kind"], "cancelled");
    let (before, left) = (count(&cut, "imported"), count(&cut, "not_reached"));
    assert!(before > 0 && left > 0, "{before} imported, {left} left");
    assert_eq!((before + left, count(&cut, "errors")), (FILES, 0));

    let ws = reopened(&fx);
    assert_eq!(ws.asset_ids().len() as u64, before);
    assert!(ws.unanchored_sidecars().is_empty());
    drop(ws);
    let done: serde_json::Value =
        serde_json::from_str(&fx.run(&args, true)).expect("one JSON document");
    assert_eq!(count(&done, "imported"), left);
    assert_eq!(count(&done, "duplicates"), before);
}

/// A dry run says that the library hides an asset, as the import does.
#[test]
fn a_dry_run_says_that_an_asset_is_hidden() {
    let fx = fixture();
    fx.import();
    let (bucket, asset_id) = sole_asset_on_disk(&fx.library);
    let chain = format!("{}.provenance.cbor", asset_id.simple());
    std::fs::remove_file(bucket.join(chain)).expect("remove the provenance chain");

    let args = ["import", path(&fx.source), "--library", path(&fx.library)];
    for extra in [
        &["--passphrase-stdin", "--dry-run", "--json"][..],
        &["--passphrase-stdin"],
    ] {
        let out = spawn(&fx.home, &[&args[..], extra].concat(), true);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("1 sidecar in this library has no provenance chain"),
            "{extra:?} stderr:\n{stderr}"
        );
    }
}

/// The dry run names each damaged file, why, and the whole copy, and the import does what it said.
#[test]
fn a_dry_run_lists_the_damaged_files_and_their_whole_copies() {
    let fx = fixture();
    fx.import();
    let image = &fx.image;
    let again = fx.home.join("again");
    std::fs::create_dir(&again).expect("create the second source");
    let video = |frames: usize| {
        let data = (0..frames).map(|at| (at * at % 251) as u8);
        let mut bytes = b"\0\0\0\x10ftypisom\0\0\0\0\0\0\x9C\x48mdat".to_vec();
        bytes.extend(data);
        bytes
    };
    let recording = [&video(40_000)[..], b"\0\0\0\x08moov"].concat();
    // Its name says nothing, and its bytes are twice those of the photo that was imported.
    write_files(
        &again,
        &[
            ("a.jpg", &[&image[..], image].concat()),
            ("b.mp4", &recording),
            ("c.mp4", &video(30_000)),
            ("d.jpg", &[image, &b"a trailer"[..]].concat()),
            ("e.jpg", b"<html>not found</html>"),
            ("f.jpg", &image[..image.len() / 2]),
        ],
    );
    let args = ["import", path(&again), "--library", path(&fx.library)];
    let args = [&args[..], &["--passphrase-stdin", "--dry-run"]].concat();
    let report = capsule(&fx.home, &[&args[..], &["--json"]].concat(), true);
    let report: serde_json::Value = serde_json::from_str(&report).expect("one JSON document");
    let files = report["outcomes"].as_array().expect("a list of files");
    let verdicts: Vec<_> = files.iter().map(|file| &file["verdict"]).collect();
    let (damaged, unsure) = ("damaged", "cannot_tell");
    // The index of the longer recording is empty, so nothing says that it is whole.
    let expected = [damaged, "not_checked", damaged, "sound", unsure, damaged];
    let expected = serde_json::json!(expected);
    assert_eq!(serde_json::json!(verdicts), expected);
    for (name, count) in [
        ("damaged", 3),
        ("damaged_without_copy", 1),
        ("cannot_tell", 1),
    ] {
        assert_eq!(report[name], count, "{name}");
    }
    let (_, asset) = sole_asset_on_disk(&fx.library);
    assert_eq!(files[0]["damaged_copy_of_asset"], asset.to_string());
    assert_eq!(files[2]["damaged_copy_of"], path(&again.join("b.mp4")));

    let told = capsule(&fx.home, &args, true);
    let alone = told
        .find("Damaged, and no whole copy was found, neither here nor by this name in the library:")
        .expect("the first list");
    let copied = told
        .find("Damaged, and there is a whole copy:")
        .expect("the second list");
    let unsure = told.find("Perhaps damaged.").expect("the third list");
    assert!(told[alone..copied].contains("f.jpg (cut short"), "{told}");
    assert!(
        told[copied..unsure].contains("a.jpg (written twice"),
        "{told}"
    );
    assert!(
        told[copied..unsure].contains("c.mp4 (it has no index"),
        "{told}"
    );
    assert!(
        told[unsure..].contains("e.jpg (it does not start like"),
        "{told}"
    );
    assert!(!told.contains("d.jpg ("), "a trailer is usual:\n{told}");
}

/// The import that follows such a dry run: what is damaged stays and is named with its whole copy, the
/// run says so with its exit code, and `--include-damaged` takes it.
#[test]
fn an_import_leaves_damaged_files_and_names_their_whole_copies() {
    let fx = fixture();
    let photos = fx.home.join("photos");
    std::fs::create_dir(&photos).expect("create the source");
    let data: Vec<u8> = (0..30_000_u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let video = [
        &b"\0\0\0\x10ftypisom\0\0\0\0\0\0\x75\x38mdat"[..],
        &data,
        b"\0\0\0\x08moov",
    ]
    .concat();
    write_files(
        &photos,
        &[
            ("cut.mp4", &video[..20_000]),
            ("twice.mp4", &[&video[..], &video].concat()),
            ("twice.xmp", b"<x/>"),
            ("whole.mp4", &video),
            ("z.mov", &video[..9_000]),
        ],
    );
    let run = |more: &[&str], code: i32| {
        let args = ["import", path(&photos), "--library", path(&fx.library)];
        let args = [&args[..], &["--passphrase-stdin"], more].concat();
        let out = spawn(&fx.home, &args, true);
        let told = String::from_utf8(out.stdout).expect("text");
        assert_eq!(out.status.code(), Some(code), "{more:?}: {told}");
        told
    };
    let json = |told: String| -> serde_json::Value { serde_json::from_str(&told).expect("JSON") };
    let dry = json(run(&["--dry-run", "--json"], 0));
    let told = run(&["--dry-run"], 0);
    let (_, summary) = told.split_once("Needs attention:").expect("a summary");
    assert_eq!(summary.matches("twice.mp4").count(), 1, "{summary}");
    let done = json(run(&["--json"], 8));
    for report in [&dry, &done] {
        assert_eq!(report["damaged"], 3);
        assert_eq!(report["beside_damaged"], 1);
    }
    assert_eq!(
        (&dry["would_import"], &done["imported"]),
        (&1.into(), &1.into())
    );
    assert_eq!(statuses(&dry).len(), statuses(&done).len());
    let (_, asset) = sole_asset_on_disk(&fx.library);
    let files = done["damaged_files"].as_array().expect("a list");
    assert_eq!(files.len(), 3);
    for file in files {
        assert_eq!(file["copy_of_asset"], asset.to_string(), "{file}");
    }
    assert_eq!(files_of(&photos).len(), 5, "nothing is deleted");

    let told = run(&[], 8);
    assert!(
        told.contains("Damaged, and there is a whole copy:"),
        "{told}"
    );
    assert!(told.contains("3 are damaged"), "{told}");
    let all = json(run(&["--include-damaged", "--json"], 0));
    assert_eq!((&all["imported"], &all["damaged"]), (&4.into(), &0.into()));
    run(&[], 0);
}

/// A library nobody has imported into yet has no account, and a dry run does not make one.
#[test]
fn a_dry_run_of_an_unused_library_leaves_it_unused() {
    let fx = fixture();
    let library = fx.home.join("unused");
    fx.run(&["library", "init", path(&library)], false);
    let before = files_of(&library);
    let args = ["import", path(&fx.source), "--library", path(&library)];
    let out = fx.run(&[&args[..], &["--dry-run"]].concat(), false);
    assert!(out.contains("1 file ("), "stdout:\n{out}");
    assert!(out.contains("nothing was imported"), "stdout:\n{out}");
    assert_eq!(files_of(&library), before);
    assert!(!library.join(".library/account.cbor").exists());
}

/// `--stream` needs the server before it admits a file: with no session the command fails, says
/// why, and imports nothing. `--json` leaves stdout empty, and the flags that contradict it are
/// refused as usage errors.
#[test]
fn a_streaming_import_without_a_session_imports_nothing() {
    let fx = fixture();
    let import = |extra: &[&str]| {
        let mut args = vec![
            "import",
            path(&fx.source),
            "--library",
            path(&fx.library),
            "--passphrase-stdin",
            "--stream",
            "--json",
        ];
        args.extend_from_slice(extra);
        spawn(&fx.home, &args, true)
    };
    let out = import(&[]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "stdout belongs to the document");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Not authenticated"),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ws = Workspace::open(&fx.library, PASSPHRASE.as_bytes(), FAST_KDF).expect("it opens");
    assert!(ws.asset_ids().is_empty(), "nothing was imported");

    assert_eq!(import(&["--staged"]).status.code(), Some(2));
}

#[test]
fn capsule_list_reports_the_sync_feed_not_the_library() {
    let fx = fixture();
    fx.import();
    let (_bucket, asset_id) = sole_asset_on_disk(&fx.library);

    let listed = capsule(&fx.home, &["list"], false);
    assert!(
        !listed.contains(&asset_id.to_string()),
        "`capsule list` reports synced assets; an offline import is not one\nstdout:\n{listed}"
    );
}

// ── The fixture image ────────────────────────────────────────────────────────

/// A real 8×8 grayscale baseline JPEG carrying an EXIF APP1 segment, built byte by byte so the
/// repository carries no binary fixture.
///
/// The EXIF block is a big-endian TIFF structure with three IFDs — IFD0 (make/model + pointers),
/// the Exif SubIFD (`DateTimeOriginal`, `OffsetTimeOriginal`, pixel dimensions) and the GPS IFD
/// (a latitude/longitude fix as EXIF rationals). The image itself is a genuine baseline JPEG:
/// a flat quantization table, a single-component `SOF0`, minimal-but-valid DC and AC Huffman
/// tables (one code each), and a one-byte entropy segment encoding a single DC-only block.
fn synthetic_jpeg() -> Vec<u8> {
    const ASCII: u16 = 2;
    const LONG: u16 = 4;
    const RATIONAL: u16 = 5;

    const MAKE: &[u8] = b"Capsule\0";
    const MODEL: &[u8] = b"Synth\0";
    // The EXIF capture time, with an explicit UTC offset so the resolved capture instant is a
    // fixed one rather than a timezone lookup.
    const DATE_TIME_ORIGINAL: &[u8] = b"2019:03:04 05:06:07\0";
    const OFFSET_TIME_ORIGINAL: &[u8] = b"+00:00\0";

    // IFD0 and the Exif SubIFD hold four entries each, the GPS IFD six: 2 count bytes + 12
    // bytes an entry + 4 next-IFD bytes.
    const IFD_LEN: u32 = 2 + 4 * 12 + 4;
    const GPS_IFD_LEN: u32 = 2 + 6 * 12 + 4;
    const IFD0_AT: u32 = 8; // immediately after the 8-byte TIFF header
    const EXIF_IFD_AT: u32 = IFD0_AT + IFD_LEN;
    const GPS_IFD_AT: u32 = EXIF_IFD_AT + IFD_LEN;
    const DATA_AT: u32 = GPS_IFD_AT + GPS_IFD_LEN;
    const MAKE_AT: u32 = DATA_AT;
    const MODEL_AT: u32 = MAKE_AT + MAKE.len() as u32;
    const DTO_AT: u32 = MODEL_AT + MODEL.len() as u32;
    const OTO_AT: u32 = DTO_AT + DATE_TIME_ORIGINAL.len() as u32;
    // Rationals are 4-byte quantities; one pad byte keeps them aligned.
    const LAT_AT: u32 = OTO_AT + OFFSET_TIME_ORIGINAL.len() as u32 + 1;
    const LON_AT: u32 = LAT_AT + 24;
    const ALT_AT: u32 = LON_AT + 24;
    const BYTE: u16 = 1;

    /// One 12-byte IFD entry whose value is an offset into the TIFF block.
    fn at(tag: u16, kind: u16, count: u32, offset: u32) -> Vec<u8> {
        let mut e = Vec::with_capacity(12);
        e.extend_from_slice(&tag.to_be_bytes());
        e.extend_from_slice(&kind.to_be_bytes());
        e.extend_from_slice(&count.to_be_bytes());
        e.extend_from_slice(&offset.to_be_bytes());
        e
    }

    /// One 12-byte IFD entry whose value fits in the 4 inline bytes.
    fn inline(tag: u16, kind: u16, count: u32, value: [u8; 4]) -> Vec<u8> {
        let mut e = Vec::with_capacity(12);
        e.extend_from_slice(&tag.to_be_bytes());
        e.extend_from_slice(&kind.to_be_bytes());
        e.extend_from_slice(&count.to_be_bytes());
        e.extend_from_slice(&value);
        e
    }

    fn rational(numerator: u32, denominator: u32) -> Vec<u8> {
        let mut r = Vec::with_capacity(8);
        r.extend_from_slice(&numerator.to_be_bytes());
        r.extend_from_slice(&denominator.to_be_bytes());
        r
    }

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM"); // big-endian
    tiff.extend_from_slice(&42u16.to_be_bytes());
    tiff.extend_from_slice(&IFD0_AT.to_be_bytes());

    // IFD0: Make, Model, and the pointers to the two sub-IFDs.
    tiff.extend_from_slice(&4u16.to_be_bytes());
    tiff.extend(at(0x010F, ASCII, MAKE.len() as u32, MAKE_AT));
    tiff.extend(at(0x0110, ASCII, MODEL.len() as u32, MODEL_AT));
    tiff.extend(at(0x8769, LONG, 1, EXIF_IFD_AT));
    tiff.extend(at(0x8825, LONG, 1, GPS_IFD_AT));
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // Exif SubIFD: capture time, its UTC offset, and the pixel dimensions.
    tiff.extend_from_slice(&4u16.to_be_bytes());
    tiff.extend(at(0x9003, ASCII, DATE_TIME_ORIGINAL.len() as u32, DTO_AT));
    tiff.extend(at(0x9011, ASCII, OFFSET_TIME_ORIGINAL.len() as u32, OTO_AT));
    tiff.extend(inline(0xA002, LONG, 1, 8u32.to_be_bytes()));
    tiff.extend(inline(0xA003, LONG, 1, 8u32.to_be_bytes()));
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // GPS IFD: 48°51'29.6"N, 2°17'40.2"W, 35.25 m above sea level.
    tiff.extend_from_slice(&6u16.to_be_bytes());
    tiff.extend(inline(0x0001, ASCII, 2, *b"N\0\0\0"));
    tiff.extend(at(0x0002, RATIONAL, 3, LAT_AT));
    tiff.extend(inline(0x0003, ASCII, 2, *b"W\0\0\0"));
    tiff.extend(at(0x0004, RATIONAL, 3, LON_AT));
    tiff.extend(inline(0x0005, BYTE, 1, [0, 0, 0, 0])); // GPSAltitudeRef: above sea level
    tiff.extend(at(0x0006, RATIONAL, 1, ALT_AT));
    tiff.extend_from_slice(&0u32.to_be_bytes());

    // The out-of-line values, in the order the offsets above declare.
    tiff.extend_from_slice(MAKE);
    tiff.extend_from_slice(MODEL);
    tiff.extend_from_slice(DATE_TIME_ORIGINAL);
    tiff.extend_from_slice(OFFSET_TIME_ORIGINAL);
    tiff.push(0); // alignment pad
    for (numerator, denominator) in [
        (48, 1),
        (51, 1),
        (296, 10),
        (2, 1),
        (17, 1),
        (402, 10),
        (3525, 100),
    ] {
        tiff.extend(rational(numerator, denominator));
    }
    assert_eq!(
        tiff.len() as u32,
        ALT_AT + 8,
        "the TIFF block must be exactly as long as its own offsets claim"
    );

    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&tiff);

    let mut jpeg = vec![0xFF, 0xD8]; // SOI
    jpeg.extend_from_slice(&[0xFF, 0xE1]); // APP1
    jpeg.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    jpeg.extend_from_slice(&app1);

    // DQT: one flat 8-bit luminance table.
    jpeg.extend_from_slice(&[0xFF, 0xDB]);
    jpeg.extend_from_slice(&(2u16 + 1 + 64).to_be_bytes());
    jpeg.push(0x00);
    jpeg.extend(std::iter::repeat_n(1u8, 64));

    // SOF0: baseline, 8-bit, 8×8, one component with no subsampling.
    jpeg.extend_from_slice(&[0xFF, 0xC0]);
    jpeg.extend_from_slice(&11u16.to_be_bytes());
    jpeg.extend_from_slice(&[0x08]); // sample precision
    jpeg.extend_from_slice(&8u16.to_be_bytes()); // height
    jpeg.extend_from_slice(&8u16.to_be_bytes()); // width
    jpeg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]); // 1 component, id 1, 1×1, table 0

    // DHT: a DC and an AC table each holding a single 1-bit code for symbol 0 — the shortest
    // pair of tables a conformant decoder accepts.
    for class_and_id in [0x00u8, 0x10] {
        jpeg.extend_from_slice(&[0xFF, 0xC4]);
        jpeg.extend_from_slice(&(2u16 + 1 + 16 + 1).to_be_bytes());
        jpeg.push(class_and_id);
        jpeg.push(1); // one code of length 1
        jpeg.extend(std::iter::repeat_n(0u8, 15));
        jpeg.push(0x00); // the symbol that code means
    }

    // SOS, then the entropy-coded data: DC category 0 ("0") followed by EOB ("0"), padded to a
    // byte with 1 bits — a single all-zero block.
    jpeg.extend_from_slice(&[0xFF, 0xDA]);
    jpeg.extend_from_slice(&8u16.to_be_bytes());
    jpeg.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
    jpeg.push(0x3F);

    jpeg.extend_from_slice(&[0xFF, 0xD9]); // EOI
    jpeg
}

/// An import that cannot write the pictures ends well, because the photo is stored whole, and says so
/// with the reason. The command it names makes them once the place is free.
#[test]
fn an_import_that_cannot_write_the_pictures_says_so() {
    let fx = fixture();
    let photo = capsule_e2e::fixtures::large_synthetic_jpeg();
    std::fs::write(fx.source.join("photo.jpg"), photo).expect("write a large photo");
    let in_the_way = fx.library.join("derivatives");
    let _ = std::fs::remove_dir_all(&in_the_way);
    std::fs::write(&in_the_way, b"no folder").expect("a file in the way");
    let library = ["--library", path(&fx.library), "--passphrase-stdin"];
    let import = [&["import", path(&fx.source), "--json"], &library[..]].concat();
    let report: serde_json::Value =
        serde_json::from_str(&fx.run(&import, true)).expect("one JSON document");
    assert_eq!(
        (count(&report, "imported"), count(&report, "errors")),
        (1, 0)
    );
    assert_eq!(count(&report, "pictures_not_written"), 1);
    let file = &report["outcomes"][0];
    assert_eq!(file["derivatives"], "not_written");
    let reason = file["pictures_not_written"].as_str().expect("the reason");
    assert!(reason.contains(path(&in_the_way)), "{reason}");

    std::fs::remove_file(&in_the_way).expect("clear the way");
    fx.run(&[&["library", "previews"], &library[..]].concat(), true);
    let (thumbnails, _, _) = derivative_tiers(&fx.library);
    assert!(thumbnails > 0);
}
