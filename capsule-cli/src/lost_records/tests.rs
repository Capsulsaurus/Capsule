use super::*;

#[test]
fn nothing_is_said_of_a_library_that_lacks_nothing() {
    assert_eq!(render(&LostRecords::default()), "");
}

#[test]
fn what_is_certain_is_told_apart_from_what_may_be_harmless() {
    let [photo, album, plain] = [1, 2, 3].map(Uuid::from_u128);
    let said = render(&LostRecords {
        create_metadata: vec![photo],
        album_documents: vec![album],
        albums_without_document: vec![plain],
        not_in_an_import_record: vec![photo, plain],
        unread: vec!["import record 7: damaged".to_owned()],
        ..LostRecords::default()
    });
    assert!(said.contains(&format!("LOST {photo}: ")), "{said}");
    assert!(said.contains(&format!("LOST {album}: ")), "{said}");
    assert!(said.contains("from a copy of the library"), "{said}");
    assert!(said.contains(&format!("note {plain}: ")), "{said}");
    assert!(said.contains("names 2 photo(s)"), "{said}");
    assert!(said.contains("not checked: import record 7"), "{said}");

    let harmless = render(&LostRecords {
        albums_without_document: vec![plain],
        ..LostRecords::default()
    });
    assert!(!harmless.contains("LOST"), "{harmless}");
}

#[test]
fn what_is_to_make_comes_with_its_command_and_a_leftover_with_its_path() {
    let root = Path::new("/photos");
    assert_eq!(render_to_make(DerivativesToMake::default(), root), "");
    let said = render_to_make(
        DerivativesToMake {
            photos: 4,
            thumbnails_torn: 3,
            previews_missing: 2,
            maybe_sent: 5,
            unread: 1,
            ..DerivativesToMake::default()
        },
        root,
    );
    assert!(said.contains("4 photo(s)"), "{said}");
    assert!(
        said.contains("capsule library previews --library /photos\n"),
        "{said}"
    );
    assert!(said.contains("of 1 photo(s) cannot be read"), "{said}");
    assert!(said.contains("note: 5 photo(s) lack"), "{said}");
    assert!(
        said.contains("Nothing here says whether the server has it"),
        "{said}"
    );

    assert_eq!(render_leftovers(&[]), "");
    let said = render_leftovers(&[PathBuf::from("/photos/media/left.bin")]);
    assert!(said.contains("harmless leftover"), "{said}");
    assert!(said.contains("/photos/media/left.bin"), "{said}");
}
