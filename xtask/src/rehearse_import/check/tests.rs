use jiff::civil::date;

use super::super::source::Kind;
use super::*;

const ID: &str = "01a2c46e-0b50-771c-a540-24f9ca14bdbe";

fn file(path: &str, sha256: &str) -> SourceFile {
    SourceFile {
        path: path.into(),
        kind: Kind::Photo,
        sha256: sha256.into(),
        bytes: 1,
        taken: None,
        modified: date(2024, 1, 1).at(0, 0, 0, 0),
    }
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn the_originals_are_told_from_what_is_written_about_them() {
    let library = tempfile::tempdir().unwrap();
    let month = library.path().join("media/2024/2024-02");
    let derivatives = library.path().join("derivatives/2024/2024-02");
    fs::create_dir_all(&month).unwrap();
    fs::create_dir_all(&derivatives).unwrap();
    let id = ID.replace('-', "");
    for own in ["sidecar.cbor", "provenance.cbor", "metadata.bin", "jpg.tmp"] {
        fs::write(month.join(format!("{id}.{own}")), own).unwrap();
    }
    fs::write(derivatives.join(format!("{id}.thumbnail.jxl")), "thumb").unwrap();
    assert!(originals(library.path()).unwrap().is_empty());

    fs::write(month.join(format!("{id}.jpg")), "abc").unwrap();
    // The SHA-256 of `abc`, from FIPS 180.
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(originals(library.path()).unwrap(), map(&[(ID, abc)]));

    fs::write(month.join(format!("{id}.dop")), "x").unwrap();
    assert!(originals(library.path()).is_err(), "two for one asset");
}

#[test]
fn a_file_is_lost_when_it_is_whole_in_neither_place() {
    let files = [file("a", "1"), file("b", "2")];
    let at_source = map(&[("a", "1"), ("b", "2")]);
    nothing_lost(&files, &at_source, &map(&[])).unwrap();
    // Moved into the library, or damaged at the source and whole in the library.
    nothing_lost(&files, &map(&[("a", "1")]), &map(&[(ID, "2")])).unwrap();
    nothing_lost(&files, &map(&[("a", "1"), ("b", "x")]), &map(&[(ID, "2")])).unwrap();
    // Gone from both, and damaged at the source.
    for at_source in [map(&[("a", "1")]), map(&[("a", "1"), ("b", "x")])] {
        let error = nothing_lost(&files, &at_source, &map(&[])).unwrap_err();
        assert!(error.to_string().contains("1 file(s)"), "{error}");
        assert!(error.to_string().ends_with(": b"), "{error}");
    }
}

#[test]
fn a_library_is_whole_with_each_content_once() {
    let files = [file("a", "1"), file("b", "2"), file("a copy", "1")];
    whole_library(&files, &map(&[("x", "1"), ("y", "2")])).unwrap();
    for wrong in [
        map(&[("x", "1")]),
        map(&[("x", "1"), ("y", "3")]),
        map(&[("x", "1"), ("y", "2"), ("z", "2")]),
        map(&[("x", "1"), ("y", "2"), ("z", "9")]),
    ] {
        assert!(whole_library(&files, &wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_source_is_untouched_when_nothing_is_changed_gone_or_new() {
    let files = [file("a", "1")];
    source_untouched(&files, &map(&[("a", "1")])).unwrap();
    for wrong in [map(&[]), map(&[("a", "2")]), map(&[("a", "1"), ("b", "1")])] {
        assert!(source_untouched(&files, &wrong).is_err(), "{wrong:?}");
    }
}

#[test]
fn a_long_list_of_differences_is_cut() {
    let many: BTreeMap<String, i32> = (0..9).map(|n| (format!("f{n}"), n)).collect();
    let error = same("files", &many, &BTreeMap::new())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("9 missing (f0, f1, f2, f3, f4, ...)"),
        "{error}"
    );
}

#[test]
fn a_moved_file_is_in_one_of_its_places_and_not_in_both() {
    let files = [file("a", "1"), file("b", "2"), file("a copy", "1")];
    let at_source = map(&[("a copy", "1"), ("b", "2")]);
    in_one_place(&files, &at_source, &map(&[(ID, "1")])).unwrap();
    // `a` is in neither, `b` in both, `b` damaged, and a file nobody made.
    for (at_source, originals) in [
        (at_source.clone(), map(&[])),
        (at_source.clone(), map(&[(ID, "1"), ("x", "2")])),
        (map(&[("a copy", "1"), ("b", "9")]), map(&[(ID, "1")])),
        (
            map(&[("a copy", "1"), ("b", "2"), ("new", "3")]),
            map(&[(ID, "1")]),
        ),
    ] {
        assert!(
            in_one_place(&files, &at_source, &originals).is_err(),
            "{at_source:?} {originals:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_rename_keeps_the_inode_and_a_copy_does_not() {
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name);
    for side in ["source", "library"] {
        fs::create_dir(at(side)).unwrap();
    }
    fs::write(at("source/a"), "a").unwrap();
    fs::write(at("source/b"), "b").unwrap();
    let before = inodes(&at("source")).unwrap();
    fs::rename(at("source/a"), at("library/a")).unwrap();
    fs::copy(at("source/b"), at("library/b")).unwrap();
    let after = inodes(&at("library")).unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(before.intersection(&after).count(), 1);
}

#[test]
fn an_original_without_a_chain_is_found_and_has_to_go_back() {
    let library = tempfile::tempdir().unwrap();
    let month = library.path().join("media/2024/2024-02");
    fs::create_dir_all(&month).unwrap();
    let id = ID.replace('-', "");
    let original = month.join(format!("{id}.jpg"));
    fs::write(&original, "abc").unwrap();
    let found = unchained(library.path()).unwrap();
    let cut = file("a", &hash(&original).unwrap());
    assert_eq!(found, map(&[(ID, &cut.sha256)]));
    let still_there = map(&[("a", &cut.sha256)]);

    assert!(is_between(&cut, &map(&[]), &found));
    assert!(!is_between(&cut, &still_there, &found), "before the rename");
    assert!(!is_between(&cut, &map(&[]), &map(&[])), "after the chain");
    assert!(
        !is_between(&file("b", "2"), &map(&[]), &found),
        "another file"
    );

    put_back(&cut, &still_there, &map(&[])).unwrap();
    assert!(put_back(&cut, &map(&[]), &map(&[])).is_err());
    assert!(put_back(&cut, &map(&[("a", "2")]), &map(&[])).is_err());
    assert!(put_back(&cut, &still_there, &found).is_err());

    // Its chain is no original, and with it the asset is whole.
    fs::write(month.join(format!("{id}.provenance.cbor")), "chain").unwrap();
    assert!(unchained(library.path()).unwrap().is_empty());
}

#[test]
fn all_but_the_last_file_of_a_killed_run_are_said_to_be_done() {
    said(0, 0).unwrap();
    said(4, 5).unwrap();
    assert!(said(0, 2).is_err());
    assert!(said(3, 5).is_err());
}

#[test]
fn an_original_has_one_dot_whatever_it_ends_in() {
    let id = ID.replace('-', "");
    for ending in ["cbor", "tmp", "bin", "jpg"] {
        let path = format!("2024/2024-02/{id}.{ending}");
        assert_eq!(asset_of_original(&path).as_deref(), Some(ID), "{ending}");
    }
    assert_eq!(ending("a.b.CBOR"), "cbor");
    for name in [
        "README",
        ".profile",
        "a.",
        "a.j#g",
        "a. a long sentence",
        "a.12345678901234567",
    ] {
        assert_eq!(ending(name), "bin", "{name}");
    }
}

#[test]
fn an_original_has_the_name_of_its_file_and_that_ending() {
    let files = [file("x/a.CBOR", "1"), file("y/b.cbor", "1")];
    let originals = map(&[(ID, "1")]);
    let check = |name: Option<&str>, ending: &str| {
        let record = Record {
            photo: None,
            name: name.map(Into::into),
            ending: ending.into(),
        };
        named(
            &files,
            &originals,
            &BTreeMap::from([(ID.to_owned(), record)]),
        )
    };
    check(Some("a.CBOR"), "cbor").unwrap();
    check(Some("b.cbor"), "cbor").unwrap();
    assert!(check(Some("a.CBOR"), "bin").is_err(), "another ending");
    assert!(check(Some("c.cbor"), "cbor").is_err(), "another name");
    assert!(check(None, "bin").is_err(), "no name");
    assert!(
        named(&files, &originals, &BTreeMap::new()).is_err(),
        "no record"
    );
}
