use jiff::civil::date;
use serde_json::json;

use super::*;

fn file(path: &str, kind: Kind) -> SourceFile {
    SourceFile {
        path: path.into(),
        kind,
        sha256: format!("hash of {path}"),
        bytes: 1,
        taken: None,
        modified: date(2024, 1, 1).at(0, 0, 0, 0),
    }
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// What a library says of `a.jpg` with `a.ARW`, `b.jpg` with `b.xmp`, and `c.ARW` alone. The id of
/// each is its name.
struct Said {
    stacks: BTreeMap<String, BTreeSet<String>>,
    timeline: BTreeSet<String>,
    attached: BTreeMap<String, Option<String>>,
}

impl Said {
    fn right() -> Self {
        Self {
            stacks: BTreeMap::from([("s".to_owned(), set(&["a.jpg", "a.ARW"]))]),
            timeline: set(&["a.jpg", "b.jpg", "c.ARW"]),
            attached: ["a.jpg", "a.ARW", "b.jpg", "b.xmp", "c.ARW"]
                .map(|id| (id.to_owned(), (id == "b.xmp").then(|| "b.jpg".to_owned())))
                .into(),
        }
    }

    fn check(&self) -> Result<()> {
        let files = [
            file("a.jpg", Kind::Photo),
            file("a.ARW", Kind::Raw),
            file("b.jpg", Kind::Photo),
            file("b.xmp", Kind::Sidecar),
            file("c.ARW", Kind::Raw),
        ];
        let records = self.attached.iter().map(|(id, photo)| {
            let record = check::Record {
                photo: photo.clone(),
                name: None,
                ending: String::new(),
            };
            (id.clone(), record)
        });
        let records = records.collect();
        let assets = files
            .iter()
            .map(|file| (file.sha256.as_str(), file.path.as_str()))
            .collect();
        grouped(&files, &assets, &self.stacks, &self.timeline, &records)
    }
}

type Change = fn(&mut Said);

#[test]
fn each_file_is_with_its_photo_or_alone() {
    Said::right().check().unwrap();
    let wrong: [(&str, Change); 9] = [
        ("an empty timeline", |said| said.timeline.clear()),
        ("a photo that is not shown", |said| {
            said.timeline.remove("b.jpg");
        }),
        ("a sidecar that is shown", |said| {
            said.timeline.insert("b.xmp".into());
        }),
        ("a sidecar on another photo", |said| {
            said.attached.insert("b.xmp".into(), Some("a.jpg".into()));
        }),
        ("a sidecar on no photo", |said| {
            said.attached.insert("b.xmp".into(), None);
        }),
        ("a photo as a sidecar", |said| {
            said.attached.insert("c.ARW".into(), Some("a.jpg".into()));
        }),
        ("no stack", |said| said.stacks.clear()),
        ("a stack with one too many", |said| {
            said.stacks.get_mut("s").unwrap().insert("c.ARW".into());
        }),
        ("a stack of others", |said| {
            said.stacks.insert("t".into(), set(&["b.jpg", "c.ARW"]));
        }),
    ];
    for (what, change) in wrong {
        let mut said = Said::right();
        change(&mut said);
        assert!(said.check().is_err(), "{what}");
    }
}

#[test]
fn an_asset_without_an_id_and_a_list_that_is_cut_are_errors() {
    let found = json!({"total": 1, "assets": [{"asset_id": "a"}]});
    assert_eq!(ids(&found).unwrap(), set(&["a"]));
    // The timeline has no total.
    ids(&json!({"assets": [{"asset_id": "a"}]})).unwrap();
    for wrong in [
        json!({"assets": [{"id": "a"}]}),
        json!({"total": 2, "assets": [{"asset_id": "a"}]}),
        json!({"total": 0}),
    ] {
        assert!(ids(&wrong).is_err(), "{wrong}");
    }
}

#[test]
fn as_many_assets_are_not_the_same_assets() {
    chosen("x", &set(&["a", "b"]), &set(&["a", "b"])).unwrap();
    for wrong in [&["a", "c"][..], &["a"], &["a", "b", "c"]] {
        assert!(chosen("x", &set(&["a", "b"]), &set(wrong)).is_err());
    }
    assert!(chosen("x", &set(&[]), &set(&[])).is_err(), "nothing chosen");
}

#[test]
fn an_export_gives_each_file_its_name_or_says_why_not() {
    let files = [
        file("x/a.jpg", Kind::Photo),
        file("x/a.jpg.dop", Kind::Sidecar),
        file("y/a.jpg", Kind::Photo),
        file("y/a.jpg.dop", Kind::Sidecar),
        file("SCAN.CBOR", Kind::Odd),
        file("README", Kind::Odd),
    ];
    let paths = |changed: &[(&str, &str)]| -> BTreeMap<String, String> {
        let right = [
            ("a.jpg", "x/a.jpg"),
            ("a.jpg.dop", "x/a.jpg.dop"),
            ("a (2).jpg", "y/a.jpg"),
            ("a (2).jpg.dop", "y/a.jpg.dop"),
            ("SCAN.CBOR", "SCAN.CBOR"),
            ("README", "README"),
        ];
        right
            .iter()
            .map(|(path, of)| {
                let now = changed.iter().find(|(from, _)| from == path);
                (
                    now.map_or(*path, |(_, to)| *to).to_owned(),
                    format!("hash of {of}"),
                )
            })
            .collect()
    };
    let photo = json!({"imported": "a.jpg", "path": "a (2).jpg", "reason": "clash"});
    let beside =
        json!({"imported": "a.jpg.dop", "path": "a (2).jpg.dop", "reason": "follows_photo"});
    let said = |renamed: &[&Value]| json!({ "renamed": renamed });
    let right = said(&[&photo, &beside]);
    assert_eq!(exported(&files, &paths(&[]), &right).unwrap(), 2);

    for changed in [
        ("SCAN.CBOR", "SCAN.cbor"),
        ("README", "README.bin"),
        ("a (2).jpg.dop", "b.jpg.dop"),
    ] {
        assert!(
            exported(&files, &paths(&[changed]), &right).is_err(),
            "{changed:?}"
        );
    }
    // A sidecar that is said to follow its photo and does not.
    let astray = json!({"imported": "a.jpg.dop", "path": "b.jpg.dop", "reason": "follows_photo"});
    let found = paths(&[("a (2).jpg.dop", "b.jpg.dop")]);
    let error = exported(&files, &found, &said(&[&photo, &astray])).unwrap_err();
    assert!(error.to_string().contains("not beside"), "{error}");

    let no_clash = json!({"imported": "README", "path": "README.bin", "reason": "clash"});
    let found = paths(&[("README", "README.bin")]);
    assert!(exported(&files, &found, &said(&[&photo, &beside, &no_clash])).is_err());
    let not_there = json!({"imported": "x", "path": "y", "reason": "clash"});
    for wrong in [
        said(&[&beside]),
        said(&[&photo]),
        said(&[&photo, &beside, &not_there]),
        json!({}),
    ] {
        assert!(exported(&files, &paths(&[]), &wrong).is_err(), "{wrong}");
    }
}

#[test]
fn a_renamed_file_keeps_its_stem_and_ending() {
    assert!(is_numbered("a (2).JPG", "a.JPG"));
    assert!(is_numbered("a (12)", "a"));
    assert!(is_numbered("a (1) (3).jpg", "a (1).jpg"));
    for wrong in [
        "b (2).JPG",
        "a (2).jpg",
        "a (2)",
        "a.JPG",
        "a (1).JPG",
        "a (x).JPG",
        "a(2).JPG",
    ] {
        assert!(!is_numbered(wrong, "a.JPG"), "{wrong}");
    }

    let long = format!("{}.CBOR", "n".repeat(230));
    assert!(is_cut(&format!("{}.CBOR", "n".repeat(220)), &long));
    assert!(is_cut(&format!("{} (2).CBOR", "n".repeat(220)), &long));
    assert!(is_cut("a_b.jpg", "a\tb.jpg"));
    assert!(is_cut("a_b. a long", "a\tb. a long"));
    for wrong in ["nn.cbor", "nn", ".CBOR", "mn.CBOR"] {
        assert!(!is_cut(wrong, &long), "{wrong}");
    }
    for length in [1, 219, 221] {
        let wrong = format!("{}.CBOR", "n".repeat(length));
        assert!(!is_cut(&wrong, &long), "{length}");
    }
    assert!(!is_cut("a_.jpg", "a\tb.jpg"), "cut although it is short");

    // The counter is before the ending, also where the ending is none an original keeps.
    assert!(is_cut("a_b (2). a long", "a\tb. a long"));
    // An imported name that has a counter of its own.
    assert!(is_cut("a_b (2).jpg", "a\tb (2).jpg"));
    // Spaces around the name are dropped, and an accent becomes one character.
    assert!(is_cut("\u{e9}_b.jpg", " e\u{301}\tb.jpg"));
    // The cut falls before a character that does not fit, and drops the dots and spaces before it.
    let accents = format!("{}\u{e9}n.jpg", "n".repeat(219));
    assert!(is_cut(&format!("{}.jpg", "n".repeat(219)), &accents));
    let dots = format!("{}. . nnnn.jpg", "n".repeat(217));
    assert!(is_cut(&format!("{}.jpg", "n".repeat(217)), &dots));
    assert!(!is_cut(&format!("{}.jpg", "n".repeat(216)), &dots));
}

#[test]
fn a_name_that_is_wrong_is_found_although_the_reason_holds() {
    let files = [
        file("x/a.jpg", Kind::Photo),
        file("y/a.jpg", Kind::Photo),
        file("x/a.jpg.dop", Kind::Sidecar),
    ];
    let check = |second: &str, sidecar: &str, renamed: Value| {
        let paths = [("a.jpg", 0), (second, 1), (sidecar, 2)]
            .map(|(path, at)| (path.to_owned(), files[at].sha256.clone()));
        exported(&files, &paths.into(), &json!({ "renamed": renamed }))
    };
    let clash = |path: &str| json!({"imported": "a.jpg", "path": path, "reason": "clash"});
    check("a (2).jpg", "a.jpg.dop", json!([clash("a (2).jpg")])).unwrap();
    for wrong in ["b.jpg", "a (2).jpeg", "a (2).JPG"] {
        assert!(
            check(wrong, "a.jpg.dop", json!([clash(wrong)])).is_err(),
            "{wrong}"
        );
    }
    // Its photo has the name it came with, so there is nothing to follow.
    let follows = json!({"imported": "a.jpg.dop", "path": "a.dop", "reason": "follows_photo"});
    let error = check("a (2).jpg", "a.dop", json!([clash("a (2).jpg"), follows])).unwrap_err();
    assert!(error.to_string().contains("has its own name"), "{error}");
}

#[test]
fn a_sidecar_has_the_whole_name_of_a_photo_that_shares_its_stem() {
    let check = |other: &str, sidecar: &str| {
        let files = [
            file("x/a.jpg", Kind::Photo),
            file("x/a.xmp", Kind::Sidecar),
            file(&format!("y/{other}"), Kind::Raw),
        ];
        let paths = ["a.jpg", sidecar, other]
            .into_iter()
            .zip(&files)
            .map(|(path, file)| (path.to_owned(), file.sha256.clone()))
            .collect();
        let follows = json!({"imported": "a.xmp", "path": sidecar, "reason": "follows_photo"});
        exported(&files, &paths, &json!({ "renamed": [follows] }))
    };
    assert_eq!(check("a.ARW", "a.jpg.xmp").unwrap(), 1);
    assert_eq!(check("A.ARW", "a.jpg.xmp").unwrap(), 1);
    // Nothing shares the stem, so the sidecar had no need of another name.
    for other in ["b.ARW", "a.b.ARW", "ab.ARW"] {
        let error = check(other, "a.jpg.xmp").unwrap_err();
        assert!(error.to_string().contains("has its own name"), "{error}");
    }
}
