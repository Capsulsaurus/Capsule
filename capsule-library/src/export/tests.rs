use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use capsule_core::domain::{GpsDatum, StackType};
use capsule_core::sidecar::{RegionShape, StackMembership, StackRole};
use gamut_core::{Dimensions, EncodeImage as _, ImageRef, Rgb16};
use gamut_png::PngEncoder;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::lifecycle::{Places, Workspace, fast_workspace};
use crate::places::Languages;

const HOME: (f64, f64) = (48.858_412, 2.294_523);

struct Library {
    ws: Workspace,
    album: Uuid,
    /// Oldest first.
    photos: Vec<Uuid>,
    _root: TempDir,
}

fn png(shade: u16) -> Vec<u8> {
    let data = vec![shade; 40 * 20 * 3];
    let image = ImageRef::<Rgb16>::new(&data, Dimensions::new(40, 20).unwrap()).unwrap();
    let mut bytes = Vec::new();
    PngEncoder::new().encode_image(image, &mut bytes).unwrap();
    bytes
}

/// `names` imported into an album called Trip, taken a day apart from 2024-06-01.
fn library(names: &[&str]) -> Library {
    let (root, source) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = fast_workspace(root.path());
    let album = ws.create_album("Trip").unwrap();
    let photos = names
        .iter()
        .zip(1_u16..)
        .map(|(name, n)| {
            let folder = source.path().join(n.to_string());
            fs::create_dir(&folder).unwrap();
            let path = folder.join(name);
            fs::write(&path, png(n * 1000)).unwrap();
            let id = ws.import_asset(album, &path).unwrap();
            let taken = format!("2024-06-{n:02}T10:00:00Z");
            ws.set_capture_timestamp(&id, taken.parse().unwrap())
                .unwrap();
            id
        })
        .collect();
    Library {
        ws,
        album,
        photos,
        _root: root,
    }
}

fn plan(ws: &Workspace, options: ExportOptions, to: &Path) -> Plan {
    let languages = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &languages,
    };
    ws.plan_export(options, to.to_owned(), places).unwrap()
}

fn paths(plan: &Plan) -> Vec<&str> {
    plan.entries().map(|entry| entry.path.as_str()).collect()
}

fn run(ws: &Workspace, plan: &Plan) -> ExportReport {
    ws.export(plan, &mut OriginalsHere, &mut |_| ControlFlow::Continue(()))
        .unwrap()
}

/// Every file under `root`, by its path.
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let path = entry.path().strip_prefix(root).unwrap();
            let name = path.to_str().unwrap().to_owned();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect()
}

fn unzipped(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    (0..zip.len())
        .map(|at| {
            let mut entry = zip.by_index(at).unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (entry.name().unwrap().into_owned(), bytes)
        })
        .collect()
}

/// Check every file against the checksums among them.
fn assert_sums(files: &BTreeMap<String, Vec<u8>>) {
    let sums = std::str::from_utf8(&files["SHA256SUMS"]).unwrap();
    let mut listed = 0;
    for line in sums.lines() {
        let (sum, path) = line.split_once("  ").unwrap();
        assert_eq!(sum, hex::encode(Sha256::digest(&files[path])), "{path}");
        listed += 1;
    }
    assert_eq!(listed + 1, files.len());
}

fn stack(ws: &mut Workspace, members: &[(Uuid, StackRole)], stack_type: StackType) {
    let stack_id = Uuid::now_v7();
    for (id, role) in members {
        let membership = StackMembership {
            stack_id,
            stack_type,
            role: *role,
            member_index: None,
            unknown: Default::default(),
        };
        ws.set_stack_membership(id, Some(membership)).unwrap();
    }
}

#[test]
fn the_share_preset_takes_away_what_the_archive_preset_keeps() {
    let mut lib = library(&["Our house.png"]);
    let (ws, id) = (&mut lib.ws, lib.photos[0]);
    ws.set_caption(&id, "Dinner <at> \"home\" & more\nSecond line")
        .unwrap();
    ws.tag_add(&id, "Family").unwrap();
    ws.set_location(&id, HOME.0, HOME.1, GpsDatum::Wgs84)
        .unwrap();
    let shape = RegionShape::Circle {
        cx: 0.5,
        cy: 0.25,
        r: 0.125,
    };
    let region = ws.add_region(&id, shape).unwrap();
    ws.add_region_label(&id, &region, "Alice").unwrap();

    let out = TempDir::new().unwrap();
    let mut share = ExportOptions::share(Selection::Library);
    share.container = Container::Folder;
    share.sidecars = Sidecars {
        xmp: true,
        json: true,
    };
    let to = out.path().join("share");
    share.selection = Selection::Search("#family".into());
    share.include_hidden = true;
    let report = run(ws, &plan(ws, share.clone(), &to));
    assert!(report.is_complete());
    let files = tree(&to);
    assert_sums(&files);
    let name = "2024-06-01_100000";
    let everything: Vec<u8> = files.values().flatten().copied().collect();
    let text = String::from_utf8_lossy(&everything);
    for secret in [
        "Our house",
        "Alice",
        "48.8584",
        "2.2945",
        "#family",
        "hidden",
    ] {
        assert!(!text.contains(secret), "{secret}");
    }
    let json: Value = serde_json::from_slice(&files[&format!("{name}.png.json")]).unwrap();
    assert_eq!(json["format"], "capsule-export-sidecar/v1");
    assert_eq!(json["location"]["precision_metres"], 1000);
    assert_eq!(json["labels"], serde_json::json!(["Family"]));
    assert_eq!(json["albums"], serde_json::json!(["Trip"]));
    let sum = hex::encode(Sha256::digest(png(1000)));
    assert_eq!(json["original_sha256"], sum.as_str());
    for what in ["file_name", "regions", "location_precision"] {
        let counted = serde_json::to_value(&report.stripped).unwrap();
        assert_eq!(counted[what], 3, "{what}");
    }

    let mut archive = ExportOptions::archive(Selection::Library);
    archive.container = Container::Folder;
    let to = out.path().join("archive");
    let report = run(ws, &plan(ws, archive, &to));
    assert!(report.stripped.is_empty());
    let files = tree(&to);
    assert_eq!(files["Trip/Our house.png"], png(1000));
    let xmp = std::str::from_utf8(&files["Trip/Our house.xmp"]).unwrap();
    for said in [
        "Dinner &lt;at&gt; &quot;home&quot; &amp; more</rdf:li></rdf:Alt></dc:title>",
        "exif:DateTimeOriginal=\"2024-06-01T10:00:00",
        "exif:GPSLatitude=\"48,51.504720N\"",
        "exif:GPSLongitude=\"2,17.671380E\"",
        "mwg-rs:Name=\"Alice\"",
        "stArea:x=\"0.5\" stArea:y=\"0.25\" stArea:d=\"0.25\"",
    ] {
        assert!(xmp.contains(said), "{said}\n{xmp}");
    }

    share.location = LocationDetail::Strip;
    let to = out.path().join("nowhere");
    run(ws, &plan(ws, share, &to));
    let files = tree(&to);
    let json: Value = serde_json::from_slice(&files[&format!("{name}.png.json")]).unwrap();
    assert_eq!(json["location"], Value::Null);
}

#[test]
fn hidden_and_trashed_photos_stay_unless_the_hidden_ones_are_asked_for() {
    let mut lib = library(&["a.png", "b.png", "c.png"]);
    lib.ws.set_hidden(&lib.photos[1], true).unwrap();
    lib.ws.soft_delete(&lib.photos[2], 0).unwrap();
    let to = Path::new("/nowhere");
    let assets = |plan: &Plan| plan.entries().map(|e| e.asset).collect::<Vec<_>>();
    let mut options = ExportOptions::archive(Selection::Library);
    options.sidecars = Sidecars::default();
    let all = plan(&lib.ws, options.clone(), to);
    assert_eq!(assets(&all), lib.photos[..1]);
    assert!(all.refused.is_empty());
    options.include_hidden = true;
    let all = plan(&lib.ws, options.clone(), to);
    assert_eq!(assets(&all), lib.photos[..2]);
    // What is asked for by name is refused aloud.
    options.include_hidden = false;
    let nobody = Uuid::now_v7();
    options.selection = Selection::Assets([lib.photos.clone(), vec![nobody]].concat());
    let named = plan(&lib.ws, options, to);
    let reasons: Vec<_> = named.refused.iter().map(|r| r.reason).collect();
    let expected = [
        RefusalReason::Hidden,
        RefusalReason::Trashed,
        RefusalReason::Unknown,
    ];
    assert_eq!(reasons, expected);
}

/// A file without the mark in a hidden stack, as an earlier build left a RAW that came later.
#[test]
fn a_file_of_a_hidden_stack_stays_too() {
    use capsule_core::domain::StackType;
    use capsule_core::sidecar::sidecar_v1::{StackMembership, StackRole};
    let mut lib = library(&["a.png", "b.png", "c.png"]);
    let stack_id = Uuid::now_v7();
    for id in &lib.photos[1..] {
        let membership = StackMembership {
            stack_id,
            stack_type: StackType::Burst,
            role: StackRole::Member,
            member_index: None,
            unknown: Default::default(),
        };
        lib.ws.set_stack_membership(id, Some(membership)).unwrap();
    }
    lib.ws.set_hidden(&lib.photos[1], true).unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.sidecars = Sidecars::default();
    let all = plan(&lib.ws, options, Path::new("/nowhere"));
    let assets: Vec<_> = all.entries().map(|e| e.asset).collect();
    assert_eq!(assets, lib.photos[..1]);
}

#[test]
fn every_selection_and_scheme_has_its_names() {
    let mut lib = library(&["IMG_1.PNG", "img_1.png", "IMG_2.png", "x.png"]);
    let extra = lib.ws.create_album("a/../b").unwrap();
    let ws = &mut lib.ws;
    ws.tag_add(&lib.photos[2], "Beach").unwrap();
    ws.set_caption(&lib.photos[0], "../../Sunset\nmore")
        .unwrap();
    let names = |ws: &Workspace, change: &dyn Fn(&mut ExportOptions)| {
        let mut options = ExportOptions::archive(Selection::Library);
        options.sidecars = Sidecars::default();
        options.folders = Folders::None;
        change(&mut options);
        let plan = plan(ws, options, Path::new("/nowhere"));
        plan.entries().map(|e| e.path.clone()).collect::<Vec<_>>()
    };
    let original = ["IMG_1.PNG", "img_1 (2).png", "IMG_2.png", "x.png"];
    assert_eq!(names(ws, &|_| {}), original);
    let trip = lib.album;
    assert_eq!(
        names(ws, &|o| o.selection = Selection::Albums(vec![trip])),
        original
    );
    assert!(names(ws, &|o| o.selection = Selection::Albums(vec![extra])).is_empty());
    assert_eq!(
        names(ws, &|o| o.selection = Selection::Search("#beach".into())),
        ["IMG_2.png"]
    );
    let day = |d| jiff::civil::date(2024, 6, d);
    assert_eq!(
        names(ws, &|o| o.selection = Selection::Dates(day(2), day(3))),
        ["img_1.png", "IMG_2.png"]
    );
    assert_eq!(
        names(ws, &|o| o.names = NameScheme::Title)[0],
        "_._.._Sunset.png"
    );
    assert_eq!(
        names(ws, &|o| o.names = NameScheme::Sequential("Trip-".into())),
        ["Trip-1.png", "Trip-2.png", "Trip-3.png", "Trip-4.png"]
    );
    assert_eq!(
        names(ws, &|o| o.names = NameScheme::Id)[3],
        format!("{}.png", lib.photos[3])
    );
    assert_eq!(
        names(ws, &|o| o.folders = Folders::AlbumMonth)[0],
        "Trip/2024/06/IMG_1.PNG"
    );
    assert_eq!(
        names(ws, &|o| o.folders = Folders::Day)[1],
        "2024-06-02/img_1.png"
    );
}

#[test]
fn a_pair_shares_one_name_and_one_archive() {
    let mut lib = library(&["a.png", "b.png", "c.png"]);
    // A stand-in for a RAW and its JPEG: what matters is that the types differ.
    let source = TempDir::new().unwrap();
    let raw = source.path().join("shot.dng");
    fs::write(&raw, [7; 900]).unwrap();
    let raw = lib.ws.import_asset(lib.album, &raw).unwrap();
    let taken = "2024-07-01T10:00:00Z".parse().unwrap();
    lib.ws.set_capture_timestamp(&raw, taken).unwrap();
    let pair = [
        (lib.photos[0], StackRole::Member),
        (raw, StackRole::Primary),
    ];
    stack(&mut lib.ws, &pair, StackType::RawJpeg);
    let burst = [
        (lib.photos[1], StackRole::Primary),
        (lib.photos[2], StackRole::Member),
    ];
    stack(&mut lib.ws, &burst, StackType::Burst);

    let mut options = ExportOptions::archive(Selection::Library);
    options.folders = Folders::None;
    options.sidecars.json = false;
    let to = Path::new("/nowhere");
    let whole = plan(&lib.ws, options.clone(), to);
    assert_eq!(whole.parts.len(), 1);
    assert_eq!(whole.parts[0].name.as_deref(), Some("capsule-export.zip"));
    let expected = [
        "shot.dng",
        "shot.dng.xmp",
        "a.png",
        "a.png.xmp",
        "b.png",
        "b.xmp",
        "c.png",
        "c.xmp",
    ];
    assert_eq!(paths(&whole), expected);

    // Too small for any group: each gets an archive of its own, and none is torn apart.
    options.split = Some(1000);
    let split = plan(&lib.ws, options.clone(), to);
    let counts: Vec<_> = split.parts.iter().map(|part| part.entries.len()).collect();
    assert_eq!(counts, [4, 2, 2]);
    let name = split.parts[0].name.as_deref();
    assert_eq!(name, Some("capsule-export-001.zip"));
    assert_eq!(split.oversized.len(), 3);

    options.stacks = Stacks::PrimaryOnly;
    options.sidecars.xmp = false;
    assert_eq!(
        paths(&plan(&lib.ws, options.clone(), to)),
        ["b.png", "shot.dng"]
    );
    // The next one stands for a stack whose primary is in the trash.
    lib.ws.soft_delete(&raw, 30).unwrap();
    assert_eq!(paths(&plan(&lib.ws, options, to)), ["a.png", "b.png"]);
}

#[test]
fn a_rendition_is_smaller_and_what_cannot_be_rendered_is_refused() {
    let mut lib = library(&["a.png"]);
    let source = TempDir::new().unwrap();
    let heic = source.path().join("b.heic");
    fs::write(&heic, b"\0\0\0\x18ftypheic\0\0\0\0heicmif1").unwrap();
    let heic = lib.ws.import_asset(lib.album, &heic).unwrap();
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::share(Selection::Library);
    options.kind = Kind::Jpeg;
    options.size = Size::LongEdge(10);
    options.container = Container::Folder;
    let made = plan(&lib.ws, options.clone(), &out.path().join("x"));
    let refusal = Refusal {
        asset: heic,
        reason: RefusalReason::NotRenderable,
    };
    assert_eq!(made.refused, [refusal]);
    let report = run(&lib.ws, &made);
    assert!(report.failed.is_empty() && !report.is_complete());
    let files = tree(&made.destination);
    let jpeg = &files["2024-06-01_100000.jpg"];
    assert!(jpeg.starts_with(&[0xFF, 0xD8]));
    // The height and the width of the frame header.
    let frame = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    assert_eq!(jpeg[frame + 5..frame + 9], [0, 5, 0, 10]);

    let places = Languages::new(["en"]).unwrap();
    let places = Places {
        finder: &(),
        languages: &places,
    };
    options.kind = Kind::Original;
    let refused = lib.ws.plan_export(options, PathBuf::new(), places);
    assert!(matches!(refused, Err(PlanError::SizeOfOriginal)));
}

#[test]
fn a_damaged_original_is_in_no_archive_and_the_rest_is() {
    for container in [Container::Zip, Container::Tar, Container::Folder] {
        let lib = library(&["a.png", "b.png", "c.png"]);
        let damaged = lib.ws.original_path(&lib.photos[1]).unwrap();
        let mut bytes = fs::read(&damaged).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&damaged, bytes).unwrap();
        let out = TempDir::new().unwrap();
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        let plan = plan(&lib.ws, options, out.path());
        let report = run(&lib.ws, &plan);
        assert!(report.finished && !report.is_complete());
        assert_eq!(report.files, 6);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].asset, lib.photos[1]);
        let files = match container {
            Container::Zip => unzipped(&out.path().join("capsule-export.zip")),
            Container::Folder => tree(out.path()),
            _ => {
                assert_eq!(tree(out.path()).len(), 1);
                continue;
            }
        };
        assert_sums(&files);
        assert!(files.keys().all(|path| !path.contains("b.")));
        assert!(lib.ws.export_jobs().unwrap().is_empty());
    }
}

#[test]
fn a_run_stopped_anywhere_resumes_to_the_same_bytes() {
    for container in [Container::Folder, Container::Zip, Container::Tgz] {
        let lib = library(&["a.png", "b.png", "c.png"]);
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        options.split = Some(20_000);
        let at_once = TempDir::new().unwrap();
        let whole = plan(&lib.ws, options, at_once.path());
        if container != Container::Folder {
            assert!(whole.parts.len() > 1);
        }
        let mut events = 0;
        lib.ws
            .export(&whole, &mut OriginalsHere, &mut |_| {
                events += 1;
                ControlFlow::Continue(())
            })
            .unwrap();
        let expected = tree(at_once.path());

        for stop in 1..events {
            let out = TempDir::new().unwrap();
            let part_way = Plan {
                id: Uuid::now_v7(),
                destination: out.path().to_owned(),
                ..whole.clone()
            };
            let mut seen = 0;
            let report = lib.ws.export(&part_way, &mut OriginalsHere, &mut |_| {
                seen += 1;
                if seen < stop {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            });
            if !report.unwrap().finished {
                let left = tree(out.path());
                assert!(left.keys().all(|name| !name.contains("partial")));
                let jobs = lib.ws.export_jobs().unwrap();
                assert_eq!(jobs.len(), 1);
                let kept = lib.ws.export_plan(&jobs[0].id).unwrap();
                assert_eq!(kept, part_way);
                let report = run(&lib.ws, &kept);
                assert!(report.is_complete());
                assert_eq!(report.files, 9);
            }
            assert!(
                tree(out.path()) == expected,
                "{container:?} stopped at {stop}"
            );
            assert!(lib.ws.export_jobs().unwrap().is_empty());
        }
    }
}

#[test]
fn a_journal_cut_off_in_a_line_and_a_file_cut_short_are_written_again() {
    let lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let plan = plan(&lib.ws, options, out.path());
    let mut finished = 0;
    lib.ws
        .export(&plan, &mut OriginalsHere, &mut |event| {
            finished += usize::from(matches!(event, Event::EntryFinished { .. }));
            if finished < 3 {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        })
        .unwrap();
    let job = lib
        .ws
        .root()
        .join(".library/exports")
        .join(plan.id.to_string());
    let journal = job.join("journal.jsonl");
    let mut lines = fs::read(&journal).unwrap();
    lines.truncate(lines.len() - 10);
    fs::write(&journal, lines).unwrap();
    fs::write(out.path().join("Trip/a.png"), &png(1000)[..5]).unwrap();
    let report = run(&lib.ws, &plan);
    assert_eq!((report.files, report.is_complete()), (6, true));
    let files = tree(out.path());
    assert_sums(&files);
    assert_eq!(files["Trip/a.png"], png(1000));
}

#[test]
fn nothing_in_the_destination_is_written_over() {
    let lib = library(&["a.png"]);
    let mut options = ExportOptions::share(Selection::Library);
    let run = |plan: &Plan| {
        lib.ws
            .export(plan, &mut OriginalsHere, &mut |_| ControlFlow::Continue(()))
    };
    let out = TempDir::new().unwrap();
    let archive = out.path().join("capsule-export.zip");
    fs::write(&archive, b"mine").unwrap();
    let zip = plan(&lib.ws, options.clone(), out.path());
    assert!(matches!(run(&zip), Err(RunError::Occupied(path)) if path == archive));
    options.container = Container::Folder;
    let folder = plan(&lib.ws, options.clone(), out.path());
    assert!(matches!(run(&folder), Err(RunError::Occupied(_))));
    assert_eq!(fs::read(&archive).unwrap(), b"mine");
    options.selection = Selection::Assets(Vec::new());
    let empty = plan(&lib.ws, options, out.path());
    assert!(matches!(run(&empty), Err(RunError::Nothing)));
    assert!(lib.ws.export_jobs().unwrap().is_empty());
}

/// Hands out a copy, as a client does that fetched it.
struct Remote(TempDir, BTreeMap<Uuid, Vec<u8>>);

impl Originals for Remote {
    fn original(&mut self, ws: &Workspace, asset: &Uuid) -> Result<Original, NoOriginal> {
        if let Ok(here) = OriginalsHere.original(ws, asset) {
            return Ok(here);
        }
        let unlisted = || NoOriginal::Asset("the server does not list it".to_owned());
        let bytes = self.1.get(asset).ok_or_else(unlisted)?;
        let path = self.0.path().join(asset.to_string());
        fs::write(&path, bytes).unwrap();
        Ok(Original::Fetched(path))
    }
}

#[test]
fn an_original_that_is_elsewhere_is_fetched_checked_and_not_kept() {
    let lib = library(&["a.png", "b.png", "c.png", "d.png"]);
    let mut there = BTreeMap::new();
    for id in &lib.photos[1..3] {
        let path = lib.ws.original_path(id).unwrap();
        there.insert(*id, fs::read(&path).unwrap());
        fs::remove_file(path).unwrap();
    }
    there.get_mut(&lib.photos[2]).unwrap().push(0);
    fs::remove_file(lib.ws.original_path(&lib.photos[3]).unwrap()).unwrap();
    let out = TempDir::new().unwrap();
    let options = ExportOptions::archive(Selection::Library);
    let plan = plan(&lib.ws, options, out.path());
    let (remote, bytes) = plan.remote();
    assert_eq!((remote, bytes > 0), (lib.photos[1..].to_vec(), true));
    let mut originals = Remote(TempDir::new().unwrap(), there);
    let report = lib
        .ws
        .export(&plan, &mut originals, &mut |_| ControlFlow::Continue(()))
        .unwrap();
    let failed: Vec<_> = report.failed.iter().map(|failure| failure.asset).collect();
    assert_eq!(failed, lib.photos[2..]);
    assert_eq!(fs::read_dir(originals.0.path()).unwrap().count(), 0);
    let files = unzipped(&out.path().join("capsule-export.zip"));
    assert_sums(&files);
    assert_eq!(files["Trip/b.png"], png(2000));
}

#[test]
fn a_photo_deleted_since_the_plan_is_left_out_and_said_so() {
    let mut lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let plan = plan(
        &lib.ws,
        ExportOptions::share(Selection::Library),
        out.path(),
    );
    lib.ws.soft_delete(&lib.photos[0], 0).unwrap();
    lib.ws.set_caption(&lib.photos[1], "Newer").unwrap();
    let report = run(&lib.ws, &plan);
    assert_eq!(report.failed[0].asset, lib.photos[0]);
    let files = unzipped(&out.path().join("capsule-export.zip"));
    let manifest: Value = serde_json::from_slice(&files["capsule-export.json"]).unwrap();
    assert_eq!(manifest["format"], "capsule-export/v1");
    let head = lib.ws.asset(&lib.photos[1]).unwrap().chain.head().unwrap();
    let entries = manifest["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["provenance_head"], head.to_string());
}

/// Export `plan` and stop it once `files` of its files are finished.
fn cut_off(ws: &Workspace, plan: &Plan, files: usize) {
    let mut finished = 0;
    let report = ws.export(plan, &mut OriginalsHere, &mut |event| {
        finished += usize::from(matches!(event, Event::EntryFinished { .. }));
        if finished < files {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    });
    assert!(!report.unwrap().finished);
}

#[test]
fn a_resumed_export_writes_over_nothing_that_was_put_in_its_way() {
    for (container, contested) in [
        (Container::Folder, "Trip/b.png"),
        (Container::Folder, "SHA256SUMS"),
        (Container::Zip, "capsule-export.zip"),
    ] {
        let lib = library(&["a.png", "b.png"]);
        let out = TempDir::new().unwrap();
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        let plan = plan(&lib.ws, options, out.path());
        cut_off(&lib.ws, &plan, 1);
        let contested = out.path().join(contested);
        fs::create_dir_all(contested.parent().unwrap()).unwrap();
        fs::write(&contested, b"mine").unwrap();
        let refused = lib.ws.export(
            &plan,
            &mut OriginalsHere,
            &mut |_| ControlFlow::Continue(()),
        );
        assert!(
            matches!(&refused, Err(RunError::Occupied(path)) if *path == contested),
            "{refused:?}"
        );
        assert_eq!(fs::read(&contested).unwrap(), b"mine");
        let left = tree(out.path());
        assert!(left.keys().all(|name| !name.contains("partial")));

        // Out of the way, the export goes on from where it was.
        fs::remove_file(&contested).unwrap();
        assert!(run(&lib.ws, &plan).is_complete());
    }
}

/// A file the user edited after the export wrote it is the user's.
#[test]
fn a_finished_file_that_was_edited_since_is_not_replaced() {
    let lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let plan = plan(&lib.ws, options, out.path());
    cut_off(&lib.ws, &plan, 1);
    let edited = out.path().join("Trip/a.png");
    fs::write(&edited, b"edited").unwrap();
    let refused = lib.ws.export(
        &plan,
        &mut OriginalsHere,
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(matches!(&refused, Err(RunError::Occupied(path)) if *path == edited));
    assert_eq!(fs::read(&edited).unwrap(), b"edited");
}

/// A run that is killed after a file has its name and before the journal says so.
#[test]
fn a_file_the_journal_missed_is_the_exports_own() {
    for (container, written) in [
        (Container::Folder, "Trip/b.png"),
        (Container::Zip, "capsule-export.zip"),
    ] {
        let lib = library(&["a.png", "b.png"]);
        let whole = TempDir::new().unwrap();
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        let at_once = plan(&lib.ws, options, whole.path());
        assert!(run(&lib.ws, &at_once).is_complete());
        let out = TempDir::new().unwrap();
        let part_way = Plan {
            id: Uuid::now_v7(),
            destination: out.path().to_owned(),
            ..at_once
        };
        cut_off(&lib.ws, &part_way, 1);
        fs::create_dir_all(out.path().join("Trip")).unwrap();
        fs::copy(whole.path().join(written), out.path().join(written)).unwrap();
        assert!(run(&lib.ws, &part_way).is_complete());
        let files = tree(out.path());
        assert_eq!(files[written], tree(whole.path())[written]);
    }
}

#[test]
fn a_photo_hidden_since_the_plan_is_left_out() {
    let mut lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let kept_out = plan(&lib.ws, options.clone(), &out.path().join("without"));
    options.include_hidden = true;
    let included = plan(&lib.ws, options, &out.path().join("with"));
    lib.ws.set_hidden(&lib.photos[0], true).unwrap();
    let report = run(&lib.ws, &kept_out);
    assert_eq!(report.failed.len(), 1);
    assert!(
        report.failed[0].reason.contains("hidden"),
        "{:?}",
        report.failed
    );
    let files = tree(&kept_out.destination);
    assert!(files.keys().all(|path| !path.contains("a.")), "{files:?}");
    assert!(run(&lib.ws, &included).is_complete());
}

/// Reaches its server for as many originals as are left to it.
struct Dropping(Remote, usize);

impl Originals for Dropping {
    fn original(&mut self, ws: &Workspace, asset: &Uuid) -> Result<Original, NoOriginal> {
        let Some(left) = self.1.checked_sub(1) else {
            return Err(NoOriginal::ForNow("no route to host".to_owned()));
        };
        self.1 = left;
        self.0.original(ws, asset)
    }
}

#[test]
fn a_lost_connection_stops_the_export_where_it_can_go_on() {
    for container in [Container::Folder, Container::Zip] {
        let lib = library(&["a.png", "b.png", "c.png"]);
        let mut there = BTreeMap::new();
        for id in &lib.photos {
            let path = lib.ws.original_path(id).unwrap();
            there.insert(*id, fs::read(&path).unwrap());
            fs::remove_file(path).unwrap();
        }
        let out = TempDir::new().unwrap();
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        let plan = plan(&lib.ws, options, out.path());
        let mut originals = Dropping(Remote(TempDir::new().unwrap(), there), 1);
        let run = |originals: &mut Dropping| {
            lib.ws
                .export(&plan, originals, &mut |_| ControlFlow::Continue(()))
        };
        let stopped = run(&mut originals);
        assert!(
            matches!(stopped, Err(RunError::Unreachable(_))),
            "{stopped:?}"
        );
        assert_eq!(lib.ws.export_jobs().unwrap().len(), 1);
        originals.1 = usize::MAX;
        assert!(run(&mut originals).unwrap().is_complete());
    }
}

#[test]
fn a_search_that_was_read_otherwise_is_said_so_in_the_plan() {
    let mut lib = library(&["a.png", "b.png"]);
    lib.ws.tag_add(&lib.photos[0], "private").unwrap();
    let remarks = |text: &str| {
        let options = ExportOptions::archive(Selection::Search(text.into()));
        let plan = plan(&lib.ws, options, Path::new("/nowhere"));
        (plan.entries().count(), plan.search_remarks)
    };
    assert_eq!(remarks("-#private").1, [""; 0]);
    let (all, said) = remarks("-#privat");
    assert!(all > 3, "the misspelt label excludes nothing");
    assert_eq!(said.len(), 1);
    // The report says so as well, and after a resume too.
    let out = TempDir::new().unwrap();
    let options = ExportOptions::archive(Selection::Search("-#privat".into()));
    let searched = plan(&lib.ws, options, out.path());
    cut_off(&lib.ws, &searched, 1);
    let kept = lib.ws.export_plan(&searched.id).unwrap();
    assert_eq!(run(&lib.ws, &kept).search_remarks, said);
    assert!(
        said[0].contains("privat") && said[0].contains("did you mean"),
        "{said:?}"
    );
}

#[test]
fn a_video_is_said_to_be_unexamined() {
    let mut lib = library(&["a.png"]);
    let source = TempDir::new().unwrap();
    let clip = source.path().join("clip.mp4");
    fs::write(&clip, b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom").unwrap();
    lib.ws.import_asset(lib.album, &clip).unwrap();
    let options = ExportOptions::share(Selection::Library);
    let plan = plan(&lib.ws, options, Path::new("/nowhere"));
    assert_eq!(
        (plan.with_embedded_location, plan.videos_unexamined),
        (0, 1)
    );
}

/// The archive preset gives every original back under the name it came with. Two photos of one stem
/// have different names, and then each has sidecars named after its whole name.
#[test]
fn an_archive_gives_originals_the_names_they_came_with() {
    let names = [
        "holiday.jpg",
        "UPPER.Final.PNG",
        "README",
        ".hidden",
        "holiday.PNG",
        "x.json",
        "trailing.",
    ];
    let lib = library(&names);
    let mut options = ExportOptions::archive(Selection::Library);
    options.folders = Folders::None;
    let zipped = plan(&lib.ws, options.clone(), Path::new("/nowhere"));
    let photos = |plan: &Plan| {
        let photos = plan.entries().filter(|entry| entry.role == Role::Original);
        photos.map(|entry| entry.path.clone()).collect::<Vec<_>>()
    };
    let mut portable = names;
    portable[6] = "trailing";
    assert_eq!(photos(&zipped), portable);
    let said = |plan: &Plan| {
        let renamed = plan.renamed.iter();
        renamed
            .map(|file| (file.imported.clone(), file.path.clone(), file.reason))
            .collect::<Vec<_>>()
    };
    let shortened = ("trailing.".into(), "trailing".into(), RenameReason::NotHeld);
    assert_eq!(said(&zipped), [shortened]);
    let of = |at: usize| {
        let its = zipped
            .entries()
            .filter(|entry| entry.asset == lib.photos[at]);
        its.map(|entry| entry.path.as_str()).collect::<Vec<_>>()
    };
    let long = ["holiday.jpg", "holiday.jpg.xmp", "holiday.jpg.json"];
    assert_eq!(of(0), long);
    let short = ["UPPER.Final.PNG", "UPPER.Final.xmp", "UPPER.Final.PNG.json"];
    assert_eq!(of(1), short);
    assert_eq!(of(2), ["README", "README.xmp", "README.json"]);
    assert_eq!(of(3), [".hidden", ".hidden.xmp", ".hidden.json"]);

    // What the names promise is what is written.
    let out = TempDir::new().unwrap();
    options.container = Container::Folder;
    let plain = plan(&lib.ws, options.clone(), out.path());
    let report = run(&lib.ws, &plain);
    assert!(report.is_complete());
    assert_eq!(report.renamed, plain.renamed);
    let files = tree(out.path());
    for (n, path) in (1_u16..).zip(photos(&plain)) {
        assert_eq!(files[&path], png(n * 1000), "{path}");
    }

    // A converted copy has the ending of its format, and is no renamed original.
    options.kind = Kind::Png;
    options.container = Container::Zip;
    options.sidecars = Sidecars::default();
    let converted = plan(&lib.ws, options, Path::new("/nowhere"));
    let converted_names = paths(&converted);
    assert_eq!(converted_names[..2], ["holiday.png", "UPPER.Final.png"]);
    assert_eq!(converted_names[4], "holiday (2).png");
    assert_eq!(converted.renamed, []);
}

/// Under another name, a file of a type Capsule has no word for keeps the ending it has in the
/// library, however long that is.
#[test]
fn an_unknown_type_keeps_its_ending_under_another_name() {
    let mut lib = library(&[]);
    let source = TempDir::new().unwrap();
    for ending in ["0123456789abcdef", "0123456789abcdefg"] {
        let path = source.path().join(format!("scan.{ending}"));
        fs::write(&path, ending).unwrap();
        lib.ws.import_asset(lib.album, &path).unwrap();
    }
    let mut options = ExportOptions::archive(Selection::Library);
    options.folders = Folders::None;
    options.sidecars = Sidecars::default();
    options.names = NameScheme::Sequential("s".into());
    let plan = plan(&lib.ws, options, Path::new("/nowhere"));
    let mut endings: Vec<_> = paths(&plan).iter().map(|path| &path[3..]).collect();
    endings.sort_unstable();
    assert_eq!(endings, ["0123456789abcdef", "bin"]);
}

/// Of two names that differ in case alone the later one gets a number, and the plan says so.
#[test]
fn a_name_that_is_taken_is_said_to_be() {
    let lib = library(&["IMG_1.JPG", "img_1.jpg", "IMG_1.png", "SHA256SUMS"]);
    let mut options = ExportOptions::archive(Selection::Library);
    options.folders = Folders::None;
    options.sidecars = Sidecars::default();
    let plan = plan(&lib.ws, options, Path::new("/nowhere"));
    let expected = ["IMG_1.JPG", "img_1 (2).jpg", "IMG_1.png", "SHA256SUMS (2)"];
    assert_eq!(paths(&plan), expected);
    let renamed: Vec<_> = plan.renamed.iter().map(|r| (r.asset, r.reason)).collect();
    let clash = RenameReason::Clash;
    assert_eq!(renamed, [(lib.photos[1], clash), (lib.photos[3], clash)]);
}

/// A RAW and a JPEG of one stem have sidecars named for their files, which a lone photo's may
/// not have too.
#[test]
fn no_two_files_of_a_plan_share_a_path() {
    let mut lib = library(&["a.png", "a.png.png", "SHA256SUMS.png"]);
    let source = TempDir::new().unwrap();
    let import = |lib: &mut Library, name: &str, bytes: &[u8]| {
        let path = source.path().join(name);
        fs::write(&path, bytes).unwrap();
        lib.ws.import_asset(lib.album, &path).unwrap()
    };
    let raw = import(&mut lib, "a.dng", &[7; 900]);
    import(&mut lib, "a.png.json", &[8; 90]);
    import(&mut lib, "b.xmp", &[9; 90]);
    import(&mut lib, "capsule-export.json", &[10; 90]);
    let pair = [
        (lib.photos[0], StackRole::Member),
        (raw, StackRole::Primary),
    ];
    stack(&mut lib.ws, &pair, StackType::RawJpeg);
    let mut options = ExportOptions::archive(Selection::Library);
    options.folders = Folders::None;
    let plan = plan(&lib.ws, options, Path::new("/nowhere"));
    let mut seen: std::collections::BTreeSet<String> = ["sha256sums", "capsule-export.json"]
        .map(str::to_owned)
        .into();
    for path in paths(&plan) {
        assert!(seen.insert(path.to_lowercase()), "{path} is given twice");
    }
    assert_eq!(plan.entries().count(), 7 * 3);
}

/// Listing changes no job, and one a newer version wrote is not gone on with.
#[test]
fn a_journal_entry_of_a_newer_version_is_kept_and_not_guessed_at() {
    let lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let plan = plan(&lib.ws, options, out.path());
    cut_off(&lib.ws, &plan, 1);
    let journal = lib
        .ws
        .root()
        .join(".library/exports")
        .join(plan.id.to_string())
        .join("journal.jsonl");
    let mut written = fs::read_to_string(&journal).unwrap();
    written.push_str("{\"checkpoint\":{\"at\":3}}\n{\"file\":{\"pa");
    fs::write(&journal, &written).unwrap();
    let jobs = lib.ws.export_jobs().unwrap();
    assert_eq!((jobs.len(), jobs[0].finished), (1, 1));
    assert_eq!(fs::read_to_string(&journal).unwrap(), written);
    let refused = lib.ws.export(
        &plan,
        &mut OriginalsHere,
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(matches!(refused, Err(RunError::Job(_))), "{refused:?}");
    assert_eq!(fs::read_to_string(&journal).unwrap(), written);
}

#[test]
fn a_cancelled_export_is_forgotten_and_its_files_stay() {
    let lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::share(Selection::Library);
    options.container = Container::Folder;
    let plan = plan(&lib.ws, options, out.path());
    lib.ws
        .export(&plan, &mut OriginalsHere, &mut |event| match event {
            Event::EntryFinished { .. } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        })
        .unwrap();
    let job = &lib.ws.export_jobs().unwrap()[0];
    assert_eq!((job.id, job.files, job.finished), (plan.id, 2, 1));
    lib.ws.cancel_export(&plan.id).unwrap();
    assert!(lib.ws.export_jobs().unwrap().is_empty());
    assert!(lib.ws.cancel_export(&plan.id).is_err());
    assert_eq!(tree(out.path()).len(), 1);
}

/// How many of the files under `root` are another name of one of them, or a temporary one.
fn strays(root: &Path) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let files = walkdir::WalkDir::new(root).into_iter().map(Result::unwrap);
    files
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            #[cfg(unix)]
            let new = {
                use std::os::unix::fs::MetadataExt as _;
                seen.insert(entry.metadata().unwrap().ino())
            };
            #[cfg(not(unix))]
            let new = seen.insert(entry.path().to_owned());
            !new || entry.path().to_string_lossy().contains("partial")
        })
        .map(|entry| entry.path().display().to_string())
        .collect()
}

/// Rule R2 and R3: a run can be killed at each step of writing any file, whichever way of moving
/// one the file system has. The next run ends with what an undisturbed one writes.
#[test]
fn a_run_killed_at_any_step_resumes_to_the_same_files() {
    let lib = library(&["a.png", "b.png", "c.png"]);
    for (container, parts) in [(Container::Folder, 1), (Container::Zip, 3)] {
        let mut options = ExportOptions::archive(Selection::Library);
        options.container = container;
        // Each photo in a part of its own.
        options.split = (container == Container::Zip).then_some(1);
        let whole = TempDir::new().unwrap();
        let undisturbed = plan(&lib.ws, options, whole.path());
        assert_eq!(undisturbed.parts.len(), parts);
        assert!(run(&lib.ws, &undisturbed).is_complete());
        let expected = tree(whole.path());

        for skipped in 0..3 {
            let mut kills = 0;
            loop {
                let out = TempDir::new().unwrap();
                let plan = Plan {
                    id: Uuid::now_v7(),
                    destination: out.path().to_owned(),
                    ..undisturbed.clone()
                };
                let at = kills;
                let first = place::kill::killed_at(at, skipped, || run(&lib.ws, &plan));
                if first.is_some() {
                    break;
                }
                // Killed once more on its way, at the same distance.
                let second = place::kill::killed_at(at, skipped, || run(&lib.ws, &plan));
                let report = second.unwrap_or_else(|| run(&lib.ws, &plan));
                assert!(report.is_complete(), "{container:?} {skipped} {at}");
                assert_eq!(strays(out.path()), [""; 0], "{container:?} {skipped} {at}");
                assert!(
                    tree(out.path()) == expected,
                    "{container:?} {skipped} {at}: the files differ"
                );
                kills += 1;
            }
            assert!(kills >= 4 * expected.len(), "{container:?}: {kills} steps");
            assert_eq!(lib.ws.export_jobs().unwrap(), []);
        }
    }
}

/// The checksums a killed run had begun with are the export's own, although the next run, which
/// has one more photo, writes others.
#[test]
fn what_a_killed_run_wrote_last_does_not_block_the_next() {
    let lib = library(&["a.png", "b.png"]);
    let out = TempDir::new().unwrap();
    let mut options = ExportOptions::archive(Selection::Library);
    options.container = Container::Folder;
    let plan = plan(&lib.ws, options, out.path());
    let original = lib.ws.original_path(&lib.photos[1]).unwrap();
    let away = original.with_extension("away");
    fs::rename(&original, &away).unwrap();
    let mut at = 0;
    while !out.path().join("SHA256SUMS").exists() {
        let ended = place::kill::killed_at(at, 0, || run(&lib.ws, &plan));
        assert!(ended.is_none(), "killed before it ended");
        at += 1;
    }
    fs::rename(&away, &original).unwrap();
    let report = run(&lib.ws, &plan);
    assert_eq!((report.files, report.is_complete()), (6, true));
    assert_sums(&tree(out.path()));
}

/// A photo in two albums is one file of a copy of the library, whose sidecar names both, and one
/// file in each album's folder. A copy of one album names no other.
#[test]
fn a_photo_in_two_albums_is_written_once_or_once_per_album_folder() {
    let mut lib = library(&["harbour.png"]);
    let family = lib.ws.create_album("Family").unwrap();
    let entry = lib.ws.add_to_album(&lib.photos[0], family).unwrap();
    assert!(entry.created);
    let sidecars = Sidecars {
        json: true,
        ..Sidecars::default()
    };
    let albums = |selection: Selection, folders: Folders| {
        let to = TempDir::new().unwrap();
        let to = to.path().join("out");
        let options = ExportOptions {
            folders,
            sidecars,
            container: Container::Folder,
            ..ExportOptions::archive(selection)
        };
        let plan = plan(&lib.ws, options, &to);
        assert!(run(&lib.ws, &plan).is_complete());
        let files = tree(&to);
        let named = files.iter().filter(|(path, _)| path.ends_with(".png.json"));
        named
            .map(|(path, bytes)| {
                let json: Value = serde_json::from_slice(bytes).unwrap();
                (path.clone(), json["albums"].clone())
            })
            .collect::<Vec<_>>()
    };
    let one = |album: &str| {
        let path = format!("{album}/harbour.png.json");
        (path, serde_json::json!([album]))
    };

    assert_eq!(
        albums(Selection::Library, Folders::None),
        [(
            "harbour.png.json".to_owned(),
            serde_json::json!(["Trip", "Family"])
        )]
    );
    assert_eq!(
        albums(Selection::Library, Folders::Album),
        [one("Family"), one("Trip")]
    );
    assert_eq!(
        albums(Selection::Albums(vec![family]), Folders::None),
        [("harbour.png.json".to_owned(), serde_json::json!(["Family"]))]
    );
}
