use std::fs;

use capsule_core::sidecar::{CaptureSource, RegionShape};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::import::exclude::Exclusions;
use crate::import::importers::signs::ForeignExports;
use crate::import::scanner::scan_with_records;
use crate::test_warnings::warnings_of;

const ASSET: &str = "01937b3a-0000-7000-8000-000000000001";
const STACK: &str = "01937b3a-0000-7000-8000-0000000000aa";

/// A folder with the files of `files`.
fn folder(files: &[(&str, &[u8])]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for (name, bytes) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    dir
}

/// A sidecar as an export writes one, with the keys of `with` over its own.
fn sidecar(with: Value) -> Vec<u8> {
    let mut document = json!({
        "format": SIDECAR_FORMAT,
        "asset_id": ASSET,
        "capture_time_imported": "2024-06-01T10:00:00Z",
        "capture_time": "2024-06-01T10:00:00Z",
        "caption": null,
        "labels": [],
        "rating": null,
        "location": null,
        "albums": ["Trip"],
        "stack": null,
        "regions": [],
        "original_sha256": "00",
    });
    let Value::Object(with) = with else {
        panic!("an object")
    };
    let own = document.as_object_mut().unwrap();
    own.remove("format");
    own.extend(with);
    // The map sorts its keys, and an export writes this one first.
    let rest = serde_json::to_string_pretty(&document).unwrap();
    format!("{{\n  \"format\": \"{SIDECAR_FORMAT}\",{}", &rest[1..]).into_bytes()
}

fn xmp() -> Vec<u8> {
    format!("{XMP_HEAD}>\n  </rdf:Description>").into_bytes()
}

struct Read {
    /// The files that would be imported.
    kept: Vec<String>,
    notes: Vec<(String, ScanNote)>,
    candidates: Vec<ImportCandidate>,
    records: BTreeMap<String, ExtractedMetadata>,
    unread: Vec<String>,
}

fn read(dir: &TempDir, exclude: &[&str]) -> Read {
    let sources = [dir.path().to_path_buf()];
    let patterns: Vec<String> = exclude.iter().map(|&p| p.to_owned()).collect();
    let (scan, index) = scan_with_records(
        &sources,
        &Exclusions::new(&patterns).unwrap(),
        ForeignExports::Refuse,
    )
    .unwrap();
    let name = |path: &Path| {
        let below = path.strip_prefix(dir.path()).unwrap();
        below.to_str().unwrap().to_owned()
    };
    let files = scan.candidates.iter().flat_map(|c| &c.source_paths);
    let mut kept: Vec<String> = files.map(|path| name(path)).collect();
    kept.sort();
    let records = kept
        .iter()
        .filter_map(|file| Some((file.clone(), index.get(&dir.path().join(file))?.clone())))
        .collect();
    Read {
        kept,
        notes: scan
            .notes
            .iter()
            .map(|(p, n)| (name(p), n.clone()))
            .collect(),
        candidates: scan.candidates,
        records,
        unread: scan.unread.keys().map(|path| name(path)).collect(),
    }
}

#[test]
fn an_export_is_its_photos_and_what_the_sidecars_say_of_them() {
    let document = sidecar(json!({
        "capture_time": "2024-05-31T08:00:00+02:00",
        "caption": "Dinner",
        "labels": ["Family", "Food"],
        "rating": 4,
        "location": { "latitude": 48.5, "longitude": 2.25, "precision_metres": null },
        "regions": [
            { "shape": { "rect": { "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2 } }, "labels": ["Alice"] },
            { "shape": { "rect": { "x": 0.9, "y": 0.1, "w": 0.2, "h": 0.2 } }, "labels": ["outside"] },
        ],
    }));
    let sums = format!(
        "{}  a.jpg\n{}  {MANIFEST}\n",
        "0".repeat(64),
        "1".repeat(64)
    );
    let dir = folder(&[
        ("Trip/a.jpg", b"photo"),
        ("Trip/a.jpg.json", &document),
        ("Trip/a.xmp", &xmp()),
        ("Trip/b.arw", b"raw"),
        ("Trip/b.arw.json", &sidecar(json!({}))),
        ("Trip/b.arw.xmp", &xmp()),
        (
            MANIFEST,
            b"{\n  \"format\": \"capsule-export/v1\",\n  \"parts\": 1\n}\n",
        ),
        (SUMS, sums.as_bytes()),
    ]);

    let read = read(&dir, &[]);

    assert_eq!(read.kept, ["Trip/a.jpg", "Trip/b.arw"]);
    assert_eq!(read.notes, []);
    let expected = ExtractedMetadata {
        taken_time: Some(ResolvedCapture {
            time: "2024-06-01T10:00:00Z".parse().unwrap(),
            tz: None,
        }),
        taken_time_source: FoldSource::Exporter,
        taken_time_correction: Some("2024-05-31T08:00:00+02:00".parse().unwrap()),
        gps: Some(GeoPoint {
            lat: 48.5,
            lon: 2.25,
        }),
        gps_source: FoldSource::Exporter,
        gps_users: vec![GeoPoint {
            lat: 48.5,
            lon: 2.25,
        }],
        description: Some("Dinner".to_owned()),
        rating: Some(4),
        labels: vec!["Family".to_owned(), "Food".to_owned()],
        regions: vec![ExtractedRegion {
            shape: RegionShape::Rect {
                x: 0.1,
                y: 0.1,
                w: 0.2,
                h: 0.2,
            },
            labels: vec!["Alice".to_owned()],
        }],
        ..ExtractedMetadata::default()
    };
    assert_eq!(read.records["Trip/a.jpg"], expected);
    let bare = &read.records["Trip/b.arw"];
    assert_eq!(bare.taken_time_correction, None);
    assert_eq!((bare.rating, &bare.description), (None, &None));
}

/// A file of the user's stays one to import, whatever it is called.
#[test]
fn a_file_that_only_looks_like_the_exports_is_kept() {
    let dir = folder(&[
        ("a.jpg", b"photo"),
        ("a.jpg.json", br#"{ "title": "another program's" }"#),
        ("b.jpg", b"photo b"),
        ("b.jpg.json", &sidecar(json!({}))),
        ("b.xmp", b"<x:xmpmeta x:xmptk=\"an editor's\"/>"),
        ("c.json", b"no JSON"),
        (MANIFEST, br#"{ "format": "something else" }"#),
        (SUMS, b"0000  a.jpg\n"),
        ("empty.json", b""),
    ]);

    let read = read(&dir, &[]);

    let mut all = vec![
        SUMS,
        "a.jpg",
        "a.jpg.json",
        "b.jpg",
        "b.xmp",
        "c.json",
        MANIFEST,
        "empty.json",
    ];
    all.sort_unstable();
    assert_eq!(read.kept, all);
    assert_eq!(read.notes, []);
}

#[test]
fn a_sidecar_that_describes_nothing_or_cannot_be_read_is_reported() {
    let unknown = b"{\"format\":\"capsule-export-sidecar/v9\",\"caption\":\"later\"}";
    let cut = &sidecar(json!({}))[..120];
    let dir = folder(&[
        ("gone.jpg.json", &sidecar(json!({ "caption": "lost" }))),
        ("gone.xmp", &xmp()),
        ("later.jpg", b"later"),
        ("later.jpg.json", unknown),
        ("later.xmp", &xmp()),
        ("cut.jpg", b"cut"),
        ("cut.jpg.json", cut),
        ("cut.jpg.xmp", &xmp()),
        ("clip.mov", b"clip"),
        ("clip.mov.json", &sidecar(json!({}))),
    ]);

    let read = read(&dir, &["*.mov"]);

    assert_eq!(read.kept, ["cut.jpg", "later.jpg"]);
    assert!(read.records.is_empty());
    let of = |file: &str| {
        let mut notes = read.notes.iter().filter(|(name, _)| name == file);
        notes.next().unwrap_or_else(|| panic!("{file}")).1.clone()
    };
    assert_eq!(read.notes.len(), 8, "{:?}", read.notes);
    assert_eq!(of("gone.jpg.json"), ScanNote::SidecarWithoutPair);
    assert_eq!(of("gone.xmp"), ScanNote::SidecarWithoutPair);
    assert_eq!(of("clip.mov"), ScanNote::Excluded);
    assert_eq!(of("clip.mov.json"), ScanNote::Excluded);
    for file in ["later.jpg.json", "later.xmp"] {
        assert!(matches!(of(file), ScanNote::UnreadableSidecar(why) if why.contains("v9")));
    }
    for file in ["cut.jpg.json", "cut.jpg.xmp"] {
        assert!(matches!(of(file), ScanNote::UnreadableSidecar(_)));
    }
}

/// An earlier import took the sidecars of an export for originals. The export of that library gives
/// each of them a sidecar of its own, and they come back as the files they were.
#[test]
fn a_file_with_a_sidecar_of_its_own_is_an_original() {
    let sums = format!("{}  {MANIFEST}\n", "1".repeat(64));
    let dir = folder(&[
        ("a.jpg.json", &sidecar(json!({}))),
        ("a.jpg.json.json", &sidecar(json!({ "caption": "a file" }))),
        ("a.jpg.xmp", &xmp()),
        ("b.xmp", &xmp()),
        ("b.xmp.json", &sidecar(json!({}))),
        ("b.xmp.xmp", &xmp()),
        ("SHA256SUMS.bin", sums.as_bytes()),
        ("SHA256SUMS.bin.json", &sidecar(json!({}))),
    ]);

    let read = read(&dir, &[]);

    assert_eq!(read.kept, ["SHA256SUMS.bin", "a.jpg.json", "b.xmp"]);
    assert_eq!(read.notes, []);
    let caption = &read.records["a.jpg.json"].description;
    assert_eq!(caption.as_deref(), Some("a file"));
}

/// A manifest that lists `entries`, each a path and its role.
fn manifest(entries: &[(&str, &str)]) -> Vec<u8> {
    let entries: Vec<Value> = entries
        .iter()
        .map(|(path, role)| json!({ "path": path, "asset": ASSET, "role": role, "size": 1 }))
        .collect();
    let entries = Value::from(entries);
    format!("{{\n  \"format\": \"capsule-export/v1\",\n  \"entries\": {entries}\n}}\n").into_bytes()
}

/// Issue #1991: an XMP that the user attached can start like Capsule's own and have either name.
/// The manifest says which it is, and a file that another program wrote over the twin is the user's.
#[test]
fn the_manifest_tells_an_attached_xmp_from_the_exports_own() {
    let (json, xmp) = (sidecar(json!({})), xmp());
    let roles = |short, long| {
        manifest(&[
            ("T/a.jpg", "original"),
            ("T/a.jpg.json", "json"),
            ("T/a.xmp", short),
            ("T/a.jpg.xmp", long),
        ])
    };
    let kept = |manifests: &[(&str, &[u8])], short: &[u8]| {
        let photo: [(&str, &[u8]); 4] = [
            ("T/a.jpg", b"photo"),
            ("T/a.jpg.json", &json),
            ("T/a.xmp", short),
            ("T/a.jpg.xmp", &xmp),
        ];
        let read = read(&folder(&[&photo[..], manifests].concat()), &[]);
        assert_eq!(read.notes, []);
        assert!(read.records.contains_key("T/a.jpg"));
        read.kept
    };
    let (short, long) = (roles("xmp", "original"), roles("original", "xmp"));
    let none = manifest(&[("T/a.jpg", "original"), ("T/a.jpg.json", "json")]);

    assert_eq!(
        kept(&[(MANIFEST, &short)], &xmp),
        ["T/a.jpg", "T/a.jpg.xmp"]
    );
    assert_eq!(kept(&[(MANIFEST, &long)], &xmp), ["T/a.jpg", "T/a.xmp"]);
    let all = ["T/a.jpg", "T/a.jpg.xmp", "T/a.xmp"];
    assert_eq!(kept(&[(MANIFEST, &none)], &xmp), all);
    assert_eq!(kept(&[(MANIFEST, &short)], b"an editor's"), all);
    // Two exports in one folder that disagree: neither file is left out.
    let both: [(&str, &[u8]); 2] = [(MANIFEST, &short), ("capsule-export (1).json", &long)];
    assert_eq!(kept(&both, &xmp), all);
}

/// Without a manifest that lists the photo, a lone XMP that starts like Capsule's is Capsule's. Of
/// two one is the user's, and both are kept. A manifest that lists the XMP as an original, but not the
/// JSON sidecar, is of a later export without JSON sidecars, and what it says of the XMP counts.
#[test]
fn without_a_manifest_an_xmp_is_left_out_only_when_it_is_alone() {
    let (json, xmp) = (sidecar(json!({})), xmp());
    let elsewhere = manifest(&[("other/a.jpg.json", "json"), ("other/a.xmp", "original")]);
    let later = String::from_utf8(manifest(&[("a.jpg.json", "json"), ("a.xmp", "original")]))
        .unwrap()
        .replace("capsule-export/v1", "capsule-export/v9");
    let without_json = manifest(&[
        ("a.jpg", "original"),
        ("a.xmp", "original"),
        ("b.jpg", "original"),
        ("b.xmp", "rendition"),
    ]);
    let by_name = ["a.jpg", "b.jpg", "b.jpg.xmp", "b.xmp"];
    let manifests: [(Option<&[u8]>, [&str; 4]); 5] = [
        (None, by_name),
        (Some(&elsewhere), by_name),
        (Some(later.as_bytes()), by_name),
        (Some(&elsewhere[..60]), by_name),
        (Some(&without_json), ["a.jpg", "a.xmp", "b.jpg", "b.xmp"]),
    ];
    for (manifest, kept) in manifests {
        let mut files: Vec<(&str, &[u8])> = vec![
            ("a.jpg", b"photo"),
            ("a.jpg.json", &json),
            ("a.xmp", &xmp),
            ("b.jpg", b"photo b"),
            ("b.jpg.json", &json),
            ("b.jpg.xmp", &xmp),
            ("b.xmp", &xmp),
        ];
        files.extend(manifest.map(|bytes| (MANIFEST, bytes)));

        let read = read(&folder(&files), &[]);

        assert_eq!(read.kept, kept);
        assert_eq!(read.notes, []);
    }
}

/// The name that only Capsule gives says which XMP is its own, with a manifest and without one. An
/// export of an earlier version numbered the user's file instead, and that is still the user's.
#[test]
fn capsules_xmp_is_known_by_its_own_name_and_a_numbered_one_is_the_users() {
    let (json, xmp) = (sidecar(json!({})), xmp());
    let listed = |own: &str, users: &str| {
        manifest(&[
            ("a.arw", "original"),
            ("a.arw.json", "json"),
            (own, "xmp"),
            (users, "original"),
        ])
    };
    for (own, users) in [
        ("a.arw.capsule.xmp", "a.arw.xmp"),
        ("a.arw.xmp", "a.arw.2.xmp"),
    ] {
        let listed = listed(own, users);
        for manifest in [Some(&listed), None] {
            let mut files: Vec<(&str, &[u8])> = vec![
                ("a.arw", b"raw"),
                ("a.arw.json", &json),
                (own, &xmp),
                // One that an earlier export wrote and the user attached.
                (users, &xmp),
            ];
            files.extend(manifest.map(|bytes| (MANIFEST, bytes.as_slice())));
            let read = read(&folder(&files), &[]);
            let mut kept = vec!["a.arw", users];
            kept.sort_unstable();
            assert_eq!(read.kept, kept, "{own}");
            assert_eq!(read.notes, []);
        }
    }
    // Also where something wrote over Capsule's, which is then a file like any other.
    let files: [(&str, &[u8]); 4] = [
        ("a.arw", b"raw"),
        ("a.arw.json", &json),
        ("a.arw.capsule.xmp", b"changed"),
        ("a.arw.xmp", &xmp),
    ];
    let kept = read(&folder(&files), &[]).kept;
    assert_eq!(kept, ["a.arw", "a.arw.capsule.xmp", "a.arw.xmp"]);
    // A manifest that calls such a file an original is believed.
    let files: [(&str, &[u8]); 4] = [
        ("a.arw", b"raw"),
        ("a.arw.json", &json),
        ("a.arw.capsule.xmp", &xmp),
        (MANIFEST, &listed("a.arw.xmp", "a.arw.capsule.xmp")),
    ];
    let read = read(&folder(&files), &[]);
    assert_eq!(read.kept, ["a.arw", "a.arw.capsule.xmp"]);
}

/// Issue #2162: the JSON of a photo has either of two names. Beside the one that only Capsule gives,
/// a file with the other is the user's, whatever it holds.
#[test]
fn a_json_sidecar_is_known_under_both_of_its_names() {
    type Files<'a> = &'a [(&'a str, &'a [u8])];

    let of = |caption: &str| sidecar(json!({ "caption": caption }));
    let (own, old) = (of("own"), of("old"));
    // Of an earlier version, of this one, and of this one with a JSON that an export once wrote.
    let cases: [(Files<'_>, &[&str]); 4] = [
        (
            &[("a.jpg.json", &own), ("a.jpg.2.json", b"{}")],
            &["a.jpg", "a.jpg.2.json"],
        ),
        (
            &[("a.jpg.capsule.json", &own), ("a.jpg.json", b"{}")],
            &["a.jpg", "a.jpg.json"],
        ),
        (
            &[("a.jpg.capsule.json", &own), ("a.jpg.json", &old)],
            &["a.jpg", "a.jpg.json"],
        ),
        (
            &[("a.jpg.capsule.json", &own), ("a.jpg.JSON", &old)],
            &["a.jpg", "a.jpg.JSON"],
        ),
    ];
    for (sidecars, kept) in cases {
        let (photo, twin) = (&b"photo"[..], xmp());
        let files = [&[("a.jpg", photo), ("a.xmp", &twin)], sidecars].concat();
        let read = read(&folder(&files), &[]);
        assert_eq!(read.kept, kept);
        assert_eq!(read.notes, []);
        assert_eq!(read.records["a.jpg"].description.as_deref(), Some("own"));
    }
}

/// A file that is itself called `a.jpg.capsule` has its usual sidecar under the other name of that
/// of `a.jpg`, also when it is left out. Without one, the sidecar is of `a.jpg`, there or not.
#[test]
fn the_other_name_of_a_json_sidecar_can_be_the_usual_one_of_a_file() {
    let json = sidecar(json!({ "caption": "whose" }));
    let files: [(&str, &[u8]); 3] = [
        ("a.jpg", b"photo"),
        ("a.jpg.capsule", b"a file"),
        ("a.jpg.capsule.json", &json),
    ];
    let both = read(&folder(&files), &[]);
    assert_eq!(both.kept, ["a.jpg", "a.jpg.capsule"]);
    assert!(both.records.contains_key("a.jpg.capsule") && !both.records.contains_key("a.jpg"));

    let left_out = read(&folder(&files), &["*.capsule"]);
    assert_eq!(left_out.kept, ["a.jpg"]);
    assert!(left_out.records.is_empty());
    let note = ("a.jpg.capsule.json".to_owned(), ScanNote::Excluded);
    assert!(left_out.notes.contains(&note), "{:?}", left_out.notes);

    let photo_left_out = read(&folder(&[files[0], files[2]]), &["*.jpg"]);
    assert!(photo_left_out.notes.contains(&note));
    let alone = read(&folder(&files[2..]), &[]);
    let note = (
        "a.jpg.capsule.json".to_owned(),
        ScanNote::SidecarWithoutPair,
    );
    assert_eq!((alone.kept, alone.notes), (vec![], vec![note]));
}

/// A manifest of a later format is reported as one, whatever its entries hold, and one of this format
/// with an entry that cannot be read is reported as that.
#[test]
fn the_warning_about_a_later_manifest_names_its_format() {
    let new_role = String::from_utf8(manifest(&[("a.jpg", "a new role")])).unwrap();
    let later = new_role.replace("capsule-export/v1", "capsule-export/v9");
    let other_shape = later.replace("\"path\"", "\"name\"");
    for (manifest, reason) in [
        (&later, "its format is capsule-export/v9"),
        (&other_shape, "its format is capsule-export/v9"),
        (&new_role, "unknown variant `a new role`"),
    ] {
        let dir = folder(&[("a.jpg", b"photo"), (MANIFEST, manifest.as_bytes())]);

        let (read, warnings) = warnings_of(|| read(&dir, &[]));

        assert_eq!(read.kept, ["a.jpg"]);
        let [warning] = &warnings[..] else {
            panic!("{warnings:?}")
        };
        assert!(warning.contains(reason), "{warning}");
    }
}

/// Files that were a stack are one again whatever they are called, in the order they had. An export
/// that is there twice gives two stacks of different files, and a lone member gives none.
#[test]
fn a_stack_is_put_together_again() {
    let member = |asset: u8, role: &str, id: &str| {
        let asset = format!("01937b3a-0000-7000-8000-0000000000{asset:02}");
        let stack = json!({ "id": id, "kind": "burst", "role": role });
        sidecar(json!({ "asset_id": asset, "stack": stack }))
    };
    let (one, two) = (member(1, "member", STACK), member(2, "primary", STACK));
    let dir = folder(&[
        ("x/1.jpg", b"1"),
        ("x/1.jpg.json", &one),
        ("x/2.jpg", b"2"),
        ("x/2.jpg.json", &two),
        ("y/1.jpg", b"1"),
        ("y/1.jpg.json", &one),
        ("y/2.jpg", b"2"),
        ("y/2.jpg.json", &two),
        ("alone.jpg", b"3"),
        ("alone.jpg.json", &member(3, "member", ASSET)),
    ]);

    let read = read(&dir, &[]);

    let mut stacks: Vec<_> = read
        .candidates
        .iter()
        .map(|c| {
            let names = c.members.iter().map(|(path, role)| {
                let path = path.strip_prefix(dir.path()).unwrap();
                (path.to_str().unwrap(), *role)
            });
            (names.collect::<Vec<_>>(), c.stack_type)
        })
        .collect();
    stacks.sort_by_key(|(names, _)| names[0].0);
    let burst = |first, second| {
        let members = vec![
            (first, MemberRole::Primary),
            (second, MemberRole::Alternate),
        ];
        (members, Some(StackType::Burst))
    };
    assert_eq!(
        stacks,
        [
            (vec![("alone.jpg", MemberRole::Primary)], None),
            burst("x/2.jpg", "x/1.jpg"),
            burst("y/2.jpg", "y/1.jpg"),
        ]
    );
}

/// An export of a stack that two files stood for gives one that the JPEG stands for.
#[test]
fn a_stack_of_two_primaries_has_one_again() {
    let member = |asset: u8| {
        let asset = format!("01937b3a-0000-7000-8000-0000000000{asset:02}");
        let stack = json!({ "id": STACK, "kind": "burst", "role": "primary" });
        sidecar(json!({ "asset_id": asset, "stack": stack }))
    };
    let dir = folder(&[
        ("1.heic", b"1"),
        ("1.heic.json", &member(1)),
        ("2.jpg", b"2"),
        ("2.jpg.json", &member(2)),
    ]);
    let read = read(&dir, &[]);
    let members = &read.candidates[0].members;
    let expected = [
        ("2.jpg", MemberRole::Primary),
        ("1.heic", MemberRole::Alternate),
    ];
    assert_eq!(
        *members,
        expected.map(|(name, role)| (dir.path().join(name), role))
    );
}

/// A coarse place corrects nothing, and what no library can hold is dropped.
#[test]
fn a_value_that_cannot_be_kept_is_dropped() {
    let said = |with: Value| record(serde_json::from_slice(&sidecar(with)).unwrap());
    let place = |lat: f64, metres: Value| json!({ "location": { "latitude": lat, "longitude": 2.0, "precision_metres": metres } });

    let coarse = said(place(48.0, json!(1000)));
    assert!(coarse.gps.is_some() && coarse.gps_users.is_empty());
    let nowhere = said(place(91.0, Value::Null));
    assert_eq!((nowhere.gps, nowhere.gps_users), (None, vec![]));
    assert_eq!(nowhere.gps_source, FoldSource::Absent);
    assert_eq!(said(json!({ "rating": 9 })).rating, None);
    assert_eq!(said(json!({ "caption": "" })).description, None);
    let odd = said(json!({ "capture_time_imported": "soon" }));
    assert!(odd.taken_time.is_some(), "the current time stands in");
    assert_eq!(odd.taken_time_correction, None);
}

/// A date that only stood in for a capture time does not become a known one by leaving in an export
/// and coming back, and gives way to that of an identical file that has one.
#[test]
fn an_exported_stand_in_date_stays_one() {
    let said = |with: Value| record(serde_json::from_slice(&sidecar(with)).unwrap());
    for (source, expected) in [
        ("filesystem", Some(CaptureSource::Filesystem)),
        ("import_clock", Some(CaptureSource::ImportClock)),
        ("embedded", None),
        ("container", None),
        ("of a later version", None),
    ] {
        let record = said(json!({ "capture_source": source }));
        assert!(record.taken_time.is_some());
        assert_eq!(record.taken_time_stand_in, expected, "{source}");
    }
    assert_eq!(said(json!({})).taken_time_stand_in, None);

    let mut guess = said(json!({ "capture_source": "filesystem" }));
    let known = said(json!({ "capture_time_imported": "2001-02-03T04:05:06Z" }));
    let mut kept = known.clone();
    kept.fill_from(&guess);
    guess.fill_from(&known);
    for record in [kept, guess] {
        assert_eq!(record.taken_time, known.taken_time);
        assert_eq!(record.taken_time_stand_in, None);
    }
}

/// Of identical files one is imported, with the labels of all of them and, of the rest, its own
/// values first. A correction of the copy counts where this record has none.
#[test]
fn a_record_is_filled_in_from_the_record_of_a_copy() {
    let said = |with: Value| record(serde_json::from_slice(&sidecar(with)).unwrap());
    let corrected = json!({
        "capture_time": "2020-01-01T00:00:00Z",
        "caption": "theirs",
        "labels": ["b", "c"],
        "rating": 2,
        "location": { "latitude": 1.0, "longitude": 2.0, "precision_metres": null },
    });
    let copy = said(corrected);
    let mut own = said(json!({ "labels": ["a", "b"], "caption": "mine" }));

    own.fill_from(&copy);

    assert_eq!(own.labels, ["a", "b", "c"]);
    assert_eq!(own.description.as_deref(), Some("mine"));
    assert_eq!(own.rating, Some(2));
    assert_eq!(own.taken_time, said(json!({})).taken_time);
    assert_eq!(own.taken_time_correction, copy.taken_time_correction);
    assert_eq!((own.gps, &own.gps_users), (copy.gps, &copy.gps_users));
    let mut both = said(json!({
        "capture_time": "2021-01-01T00:00:00Z",
        "location": { "latitude": 3.0, "longitude": 4.0, "precision_metres": null },
    }));
    let before = both.clone();
    both.fill_from(&copy);
    assert_eq!(both.taken_time_correction, before.taken_time_correction);
    assert_eq!(both.gps, before.gps);
    assert_eq!(
        both.gps_users,
        [before.gps_users, copy.gps_users.clone()].concat()
    );
    let mut none = ExtractedMetadata::default();
    none.fill_from(&copy);
    assert_eq!(none, copy);
}

/// Pipeline S1: a manifest whose source fails after its format was found is reported, and the names
/// decide as without one.
#[test]
fn a_manifest_that_a_failing_source_keeps_from_being_read_is_reported() {
    use crate::import::steady::faults::{Op, fail_from};

    // Only the read after the first 256 bytes fails, so there have to be more of them.
    let photos: Vec<String> = (0..500).map(|n| format!("other/{n}.jpg")).collect();
    let mut entries: Vec<(&str, &str)> = photos.iter().map(|p| (p.as_str(), "original")).collect();
    entries.push(("a.xmp", "original"));
    let dir = folder(&[
        ("a.jpg", b"photo"),
        ("a.jpg.json", &sidecar(json!({}))),
        ("a.xmp", &xmp()),
        (MANIFEST, &manifest(&entries)),
    ]);
    fail_from(&dir.path().join(MANIFEST), Op::Read, HEAD_BYTES, u32::MAX);

    let read = read(&dir, &[]);

    assert_eq!(read.kept, ["a.jpg"]);
    let [(name, ScanNote::UnreadableManifest(reason))] = &read.notes[..] else {
        panic!("{:?}", read.notes)
    };
    assert_eq!(name, MANIFEST);
    assert!(!reason.is_empty());
}

/// Pipeline S11: whichever read of the export's own files finds that the source went away ends the
/// scan.
#[test]
fn an_export_that_goes_away_ends_the_scan_at_any_read() {
    use crate::import::roots::SourceGone;
    use crate::import::steady::faults::{Op, lose};

    let manifest = manifest(&[("a.jpg.json", "json"), ("a.xmp", "xmp")]);
    let sums = format!("{}  {MANIFEST}\n", "1".repeat(64));
    // A sidecar and a manifest are read for the signs of another service's export, then to find their
    // format, and then whole.
    for (name, reads) in [("a.jpg.json", 3), ("a.xmp", 1), (MANIFEST, 3), (SUMS, 1)] {
        for passes in 0..=reads {
            let dir = folder(&[
                ("a.jpg", b"photo"),
                ("a.jpg.json", &sidecar(json!({}))),
                ("a.xmp", &xmp()),
                (MANIFEST, &manifest),
                (SUMS, sums.as_bytes()),
            ]);
            let source = dir.path().to_path_buf();
            let file = source.join(name);
            lose(&source, &file, Op::Open, passes);
            let scanned = scan_with_records(
                std::slice::from_ref(&source),
                &Exclusions::default(),
                ForeignExports::Refuse,
            );
            if passes == reads {
                assert!(scanned.is_ok(), "{name} is read {reads} times");
            } else {
                let error = scanned.unwrap_err();
                assert_eq!(
                    error.downcast_ref(),
                    Some(&SourceGone(source, Some(file))),
                    "{name}"
                );
            }
        }
    }
}

/// Pipeline S10: a photo is not imported without what its sidecar says because that could not be read,
/// and none of the export's own files is taken for one of the user's. The next scan reads them all.
#[test]
fn a_photo_whose_sidecar_does_not_read_is_not_imported() {
    use crate::import::steady::faults::{Op, fail, fail_from};

    let caption = "x".repeat(400);
    let dir = folder(&[
        ("a.jpg", b"a"),
        ("a.jpg.json", &sidecar(json!({ "caption": caption }))),
        ("a.jpg.xmp", &xmp()),
        ("b.jpg", b"b"),
        ("b.jpg.json", &sidecar(json!({}))),
    ]);
    let json = dir.path().join("a.jpg.json");
    let whole = read(&dir, &[]);
    assert_eq!((whole.records.len(), whole.unread.len()), (2, 0));

    // At its start, which tells what it is, and behind it.
    for from in [0, HEAD_BYTES] {
        // Two looks at it ask four times each.
        fail_from(&json, Op::Read, from, 8);
        let read = read(&dir, &[]);
        assert_eq!(read.unread, ["a.jpg", "a.jpg.json", "a.jpg.xmp"], "{from}");
        assert!(!read.records.contains_key("a.jpg"));
        assert!(read.records.contains_key("b.jpg"));
    }
    fail(&dir.path().join("a.jpg.xmp"), Op::Read, 4);
    assert_eq!(read(&dir, &[]).unread, ["a.jpg.xmp"]);
    let again = read(&dir, &[]);
    assert_eq!((again.kept, again.unread), (whole.kept, vec![]));
}

/// Without a manifest that reads, nothing says which of two XMP files is the export's own. Neither is
/// imported as the user's until it does.
#[test]
fn two_xmp_files_wait_for_a_manifest_that_does_not_read() {
    use crate::import::steady::faults::{Op, fail_from};

    let photos: Vec<String> = (0..500).map(|n| format!("other/{n}.jpg")).collect();
    let mut entries: Vec<(&str, &str)> = photos.iter().map(|p| (p.as_str(), "original")).collect();
    entries.extend([
        ("a.jpg.json", "json"),
        ("a.jpg.xmp", "xmp"),
        ("a.xmp", "original"),
    ]);
    let dir = folder(&[
        ("a.jpg", b"photo"),
        ("a.jpg.json", &sidecar(json!({}))),
        ("a.jpg.xmp", &xmp()),
        ("a.xmp", &xmp()),
        (MANIFEST, &manifest(&entries)),
    ]);
    // Two looks at it ask four times each.
    fail_from(&dir.path().join(MANIFEST), Op::Read, HEAD_BYTES, 8);
    assert_eq!(read(&dir, &[]).unread, ["a.jpg.xmp", "a.xmp"]);
    let again = read(&dir, &[]);
    assert_eq!(again.kept, ["a.jpg", "a.xmp"]);
    assert!(again.unread.is_empty());
}
