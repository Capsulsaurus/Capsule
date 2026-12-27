use super::*;

/// Whether `pattern` leaves out `path` in an import of `/photos`.
fn left_out(pattern: &str, path: &str) -> bool {
    Exclusions::new(&[pattern])
        .unwrap()
        .within(&["/photos".into()])
        .excludes(Path::new(path))
}

#[test]
fn a_name_matches_at_any_depth_in_any_case_and_a_folder_with_all_it_holds() {
    assert!(left_out("*.mov", "/photos/a.mov"));
    assert!(left_out("*.mov", "/photos/2019/trip/IMG_1.MOV"));
    assert!(!left_out("*.mov", "/photos/a.mov.jpg"));
    assert!(left_out("@eaDir", "/photos/2019/@eaDir/a.jpg/thumb.jpg"));
    assert!(!left_out("@eaDir", "/photos/2019/@eaDir2/a.jpg"));
    assert!(left_out("photos", "/photos/a.jpg"));
}

#[test]
fn a_folder_pattern_leaves_a_file_of_that_name() {
    assert!(left_out("cache/", "/photos/x/cache/a.jpg"));
    assert!(!left_out("cache/", "/photos/x/cache"));
    assert!(left_out("cache", "/photos/x/cache"));
}

#[test]
fn a_path_is_matched_from_the_source_and_an_absolute_one_whole() {
    assert!(left_out("2019/raw", "/photos/2019/raw/a.arw"));
    assert!(left_out("./2019/raw", "/photos/2019/raw/a.arw"));
    assert!(!left_out("2019/raw", "/photos/old/2019/raw/a.arw"));
    assert!(left_out("**/2019/raw", "/photos/old/2019/raw/a.arw"));
    assert!(left_out("*/a.jpg", "/photos/x/a.jpg"));
    assert!(!left_out("*/a.jpg", "/photos/x/y/a.jpg"));
    #[cfg(unix)]
    {
        assert!(left_out("/photos/x", "/photos/x/a.jpg"));
        assert!(!left_out("/x", "/photos/x/a.jpg"));
    }
}

/// The names above the source are not the user's to have matched by accident.
#[test]
fn a_folder_above_the_source_is_not_matched() {
    let exclusions = Exclusions::new(&["home"]).unwrap();
    let within = exclusions.within(&["/home/me/photos".into()]);
    assert!(!within.excludes(Path::new("/home/me/photos/a.jpg")));
}

#[test]
fn a_source_that_is_one_file_is_matched_by_its_name() {
    let exclusions = Exclusions::new(&["*.mov"]).unwrap();
    let within = exclusions.within(&["/photos/a.MOV".into(), "/photos/a.jpg".into()]);
    assert!(within.excludes(Path::new("/photos/a.MOV")));
    assert!(!within.excludes(Path::new("/photos/a.jpg")));
}

#[test]
fn overlapping_sources_agree_on_a_file() {
    let exclusions = Exclusions::new(&["b/x.jpg"]).unwrap();
    for sources in [["/a", "/a/b"], ["/a/b", "/a"]] {
        let within = exclusions.within(&sources.map(PathBuf::from));
        assert!(within.excludes(Path::new("/a/b/x.jpg")));
    }
}

#[test]
fn a_pattern_that_is_no_glob_is_refused_by_name() {
    for pattern in ["[a", "", "/", "./"] {
        let error = Exclusions::new(&["*.mov", pattern]).unwrap_err();
        assert_eq!(error.pattern, pattern);
    }
}
