use capsule_core::domain::MemberRole;
use capsule_core::metadata::AssetType;

use super::*;

fn candidate(path: &str) -> ImportCandidate {
    ImportCandidate {
        source_paths: vec![path.into()],
        detected_type: AssetType::Photo,
        stack_type: None,
        detection_method: None,
        detection_key: None,
        members: vec![(path.into(), MemberRole::Primary)],
    }
}

fn scan(paths: &[&str]) -> ScanResult {
    ScanResult {
        candidates: paths.iter().map(|path| candidate(path)).collect(),
        ..ScanResult::default()
    }
}

fn sources(paths: &[&str]) -> Vec<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

/// The album name of the file at `path`.
fn name_of<'a>(folders: &'a FolderAlbums, path: &str) -> Option<&'a str> {
    folders
        .of(&candidate(path))
        .map(|(_, album)| album.name.as_str())
}

#[test]
fn a_file_belongs_to_the_top_folder_it_is_under_and_a_loose_one_to_none() {
    let files = ["/s/a/1.jpg", "/s/a/deep/er/2.jpg", "/s/b/3.jpg", "/s/4.jpg"];
    let norway = Uuid::from_u128(1);
    let albums = [(norway, "a".to_owned()), (Uuid::from_u128(2), "x".into())];
    let folders = FolderAlbums::new(&scan(&files), &sources(&["/s"]), &albums).unwrap();

    let names = files.map(|file| name_of(&folders, file));
    assert_eq!(names, [Some("a"), Some("a"), Some("b"), None]);
    let mapped: Vec<_> = folders.iter().map(|(f, a)| (f, a.album)).collect();
    assert_eq!(
        mapped,
        [(Path::new("/s/a"), Some(norway)), (Path::new("/s/b"), None)]
    );
}

#[test]
fn a_file_named_as_a_source_and_a_relative_source_are_read_the_same_way() {
    let files = ["./a/1.jpg", "one.jpg", "../b/c/2.jpg"];
    let from = sources(&[".", "one.jpg", "../b"]);
    let folders = FolderAlbums::new(&scan(&files), &from, &[]).unwrap();
    let names = files.map(|file| name_of(&folders, file));
    assert_eq!(names, [Some("a"), None, Some("c")]);
}

#[test]
fn of_sources_inside_each_other_the_outermost_names_the_folder() {
    let files = ["/s/a/b/1.jpg"];
    for from in [["/s", "/s/a"], ["/s/a", "/s"]] {
        let folders = FolderAlbums::new(&scan(&files), &sources(&from), &[]).unwrap();
        assert_eq!(name_of(&folders, files[0]), Some("a"), "{from:?}");
    }
}

#[test]
fn names_that_the_label_rule_writes_alike_are_one_album() {
    // The same name composed and decomposed, as Linux and macOS write it.
    let files = ["/s/caf\u{e9}/1.jpg", "/t/cafe\u{301}/2.jpg"];
    let from = sources(&["/s", "/t"]);
    let id = Uuid::from_u128(1);
    let albums = [(id, "cafe\u{301}".to_owned())];
    let folders = FolderAlbums::new(&scan(&files), &from, &albums).unwrap();
    for file in files {
        let candidate = candidate(file);
        let (_, album) = folders.of(&candidate).unwrap();
        assert_eq!((album.name.as_str(), album.album), ("caf\u{e9}", Some(id)));
    }
}

#[test]
fn two_albums_of_a_folders_name_are_refused_and_named() {
    let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let albums = [(two, "a".to_owned()), (one, "a".to_owned())];
    let refused = FolderAlbums::new(&scan(&["/s/a/1.jpg"]), &sources(&["/s"]), &albums);
    let error = refused.unwrap_err();
    assert_eq!(
        error,
        FolderAlbumError::SeveralAlbums {
            folder: "/s/a".into(),
            name: "a".to_owned(),
            albums: vec![one, two],
        }
    );
    assert!(error.to_string().contains(&one.to_string()), "{error}");

    // Two albums of a name that no folder has are nobody's concern.
    let fine = FolderAlbums::new(&scan(&["/s/b/1.jpg"]), &sources(&["/s"]), &albums);
    assert!(fine.is_ok());
}

#[test]
fn a_folder_whose_name_no_album_can_have_is_refused() {
    let refused = FolderAlbums::new(&scan(&["/s/ /1.jpg"]), &sources(&["/s"]), &[]);
    assert!(matches!(refused, Err(FolderAlbumError::BadName { .. })));
}

#[cfg(unix)]
#[test]
fn a_folder_whose_name_is_not_text_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let name = std::ffi::OsStr::from_bytes(b"/s/\xff/1.jpg");
    let mut scan = scan(&["/s/x"]);
    scan.candidates[0].source_paths = vec![name.into()];
    scan.candidates[0].members = vec![(name.into(), MemberRole::Primary)];
    let refused = FolderAlbums::new(&scan, &sources(&["/s"]), &[]);
    assert!(matches!(refused, Err(FolderAlbumError::NotText(_))));
}
