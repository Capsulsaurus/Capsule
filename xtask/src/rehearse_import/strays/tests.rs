use serde_json::json;

use super::*;

#[test]
fn a_copying_import_gets_only_what_no_import_takes() {
    let (all, some) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let strays = plant(all.path(), true).unwrap();
    assert_eq!(strays.len(), BESIDE.len());
    assert_eq!(
        without(&strays, check::hashes(all.path()).unwrap())
            .unwrap()
            .len(),
        0
    );
    let strays = plant(some.path(), false).unwrap();
    assert!(strays.values().all(|stray| stray.because == NEVER));
    assert_eq!(check::hashes(some.path()).unwrap().len(), strays.len());
}

#[test]
fn a_stray_that_is_gone_or_changed_is_found() {
    let folder = tempfile::tempdir().unwrap();
    let strays = plant(folder.path(), true).unwrap();
    fs::write(folder.path().join("a.jpg"), "a photo").unwrap();
    let left = without(&strays, check::hashes(folder.path()).unwrap()).unwrap();
    assert_eq!(left.into_keys().collect::<Vec<_>>(), ["a.jpg"]);

    fs::write(folder.path().join("unfinished.tmp"), "changed").unwrap();
    fs::remove_file(folder.path().join(".DS_Store")).unwrap();
    let error = without(&strays, check::hashes(folder.path()).unwrap())
        .unwrap_err()
        .to_string();
    assert!(error.contains("1 missing (.DS_Store)"), "{error}");
    assert!(error.contains("1 different (unfinished.tmp"), "{error}");
}

#[test]
fn every_file_of_the_other_library_stays() {
    let folder = tempfile::tempdir().unwrap();
    fs::create_dir_all(folder.path().join("lib/media")).unwrap();
    fs::write(folder.path().join("lib/media/a.jpg"), "a").unwrap();
    let strays = of_library(folder.path(), "lib").unwrap();
    assert_eq!(strays["lib/media/a.jpg"].because, OTHER_LIBRARY);
    assert_eq!(strays.len(), 1);
}

#[test]
fn a_report_has_to_name_each_stray_with_its_reason_and_nothing_else() {
    let stray = Stray {
        sha256: "1".into(),
        because: NEVER,
    };
    let strays = Strays::from([("a/.DS_Store".to_owned(), stray)]);
    let line = |path: &str, because: &str| json!({"path": path, "status": "left_in_place", "left_because": because});
    let report =
        |count: usize, lines: Vec<Value>| json!({"left_in_place": count, "outcomes": lines});
    let good = line("/s/a/.DS_Store", NEVER);
    let imported = json!({"path": "/s/b.jpg", "status": "imported"});
    let source = Path::new("/s");
    named(&report(1, vec![good.clone(), imported]), source, &strays).unwrap();
    for wrong in [
        report(0, vec![]),
        report(1, vec![line("/s/a/.DS_Store", RESERVED)]),
        report(2, vec![good.clone(), line("/s/b.jpg", NEVER)]),
        report(2, vec![good]),
    ] {
        assert!(named(&wrong, source, &strays).is_err(), "{wrong}");
    }
}
