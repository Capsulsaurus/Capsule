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

/// Whether `pattern` leaves out the folder at `path` in an import of `/photos`.
fn folder_left_out(pattern: &str, path: &str) -> bool {
    Exclusions::new(&[pattern])
        .unwrap()
        .within(&["/photos".into()])
        .excludes_folder(Path::new(path))
}

/// A pattern that matches some names in a folder says nothing about the folder.
#[test]
fn a_folder_is_left_out_by_its_own_path_and_not_by_what_a_name_in_it_could_be() {
    for pattern in [
        "_*", "?", "_", "trip/_*", "trip/?", "./?", "*.jpg", "trip/*/", "./*/",
    ] {
        let folder = if pattern.starts_with("./") {
            "/photos"
        } else {
            "/photos/trip"
        };
        assert!(!folder_left_out(pattern, folder), "{pattern}");
    }
    assert!(folder_left_out("_*", "/photos/_x"));
    assert!(folder_left_out("_*", "/photos/_x/y"));
    for pattern in [
        "trip", "trip/", "TRIP/", "./trip", "./trip/", "*", "*/", "./*", "./*/",
    ] {
        assert!(folder_left_out(pattern, "/photos/trip"), "{pattern}");
        assert!(folder_left_out(pattern, "/photos/trip/y"), "{pattern}");
    }
    assert!(folder_left_out("photos/", "/photos"));
    #[cfg(unix)]
    for pattern in [
        "/photos/trip",
        "/photos/trip/",
        "/photos/trip/*",
        "/photos/*/",
    ] {
        assert!(folder_left_out(pattern, "/photos/trip"), "{pattern}");
    }
}

/// A folder is left out exactly where a file right in it and one deeper are, whatever their names.
#[test]
fn a_pattern_for_all_in_a_folder_leaves_out_the_folder() {
    for pattern in [
        "x/*", "x/**", "x/**/*", "x/**/**", "x/**/", "x/*/*", "x/*/**", "x/*/",
    ] {
        let all_out =
            left_out(pattern, "/photos/x/a.jpg") && left_out(pattern, "/photos/x/y/b.jpg");
        assert_eq!(folder_left_out(pattern, "/photos/x"), all_out, "{pattern}");
    }
    for pattern in [
        "x/*",
        "x/**",
        "x/**/*",
        "x/?*",
        "x/***",
        "x/{*,b}",
        "x/{?,??*}",
        "{x/*,y/*}",
        "x/[!/]*",
    ] {
        assert!(folder_left_out(pattern, "/photos/x"), "{pattern}");
    }
    for pattern in [
        "x/??*",
        "x/*.*",
        "x/{?,_*}",
        "x/{?,??}",
        "x/{?,*.*}",
        "x/[!.]*",
        "x/[!a]*",
        "x/*[!~]",
    ] {
        assert!(!folder_left_out(pattern, "/photos/x"), "{pattern}");
    }
    for pattern in ["*", "**", "./*", "./**"] {
        assert!(folder_left_out(pattern, "/photos"), "{pattern}");
    }
}

/// A `\` before a `/` is a part of the pattern, not the end of one.
#[cfg(unix)]
#[test]
fn an_escaped_separator_is_a_separator() {
    for pattern in [r"trip\/*", r"trip\/**"] {
        assert!(left_out(pattern, "/photos/trip/a.jpg"), "{pattern}");
        assert!(folder_left_out(pattern, "/photos/trip"), "{pattern}");
        assert!(!folder_left_out(pattern, "/photos/other"), "{pattern}");
    }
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

#[test]
fn a_pattern_that_starts_at_the_source_is_a_path() {
    assert!(left_out("./*.mov", "/photos/top.mov"));
    assert!(!left_out("./*.mov", "/photos/sub/deep.mov"));
    assert!(left_out("././*.mov", "/photos/top.mov"));
    assert!(left_out("./cache/", "/photos/cache/a.jpg"));
    assert!(!left_out("./cache/", "/photos/x/cache/a.jpg"));
}

#[cfg(unix)]
#[test]
fn a_parent_in_the_source_or_the_pattern_is_resolved() {
    let excludes = |pattern: &str, source: &str, path: &str| {
        let within = Exclusions::new(&[pattern])
            .unwrap()
            .within(&[source.into()]);
        within.excludes(Path::new(path))
    };
    let (source, path) = ("/work/../photos", "/work/../photos/sub/a.jpg");
    assert!(excludes("/photos/sub", source, path));
    assert!(excludes(
        "/other/../photos/sub",
        "/photos",
        "/photos/sub/a.jpg"
    ));
    assert!(excludes("sub/*.jpg", source, path));
    assert!(!excludes("/photos/other", source, path));
    // The source's own name is the folder it leads to.
    assert!(excludes("photos", "/photos/sub/..", "/photos/sub/../a.jpg"));
}

/// `"$DIR//sub"` is what `"$DIR/sub"` gives where `DIR` ends in a `/`.
#[cfg(unix)]
#[test]
fn a_repeated_separator_and_a_dot_part_in_an_absolute_pattern_are_dropped() {
    for pattern in [
        "/photos//sub",
        "/photos/./sub",
        "//photos/sub",
        "/./photos/sub",
        "/photos/.//./sub",
        "/photos//sub//",
        "/photos/./sub/./",
        "/photos/x/..//./sub",
        "/photos//sub/*",
        "/photos/./sub/**",
    ] {
        assert!(left_out(pattern, "/photos/sub/a.jpg"), "{pattern}");
        assert!(folder_left_out(pattern, "/photos/sub"), "{pattern}");
        assert!(!left_out(pattern, "/photos/other/a.jpg"), "{pattern}");
    }
    // The `/` at the end still matches folders only.
    assert!(left_out("/photos//sub", "/photos/sub"));
    assert!(!left_out("/photos//sub//", "/photos/sub"));
    // A name that starts with a full stop is no `.` part.
    assert!(left_out("/photos//.sub", "/photos/.sub/a.jpg"));
    assert!(!left_out("/photos//.sub", "/photos/sub/a.jpg"));
}

#[test]
fn a_repeated_separator_and_a_dot_part_in_a_relative_pattern_are_dropped() {
    for pattern in [
        "2019//raw",
        "2019/./raw",
        ".//2019/raw",
        "./2019/.//./raw",
        "2019/raw/.",
        "2019//raw//",
        "2019/./raw/./",
        "2019//raw/*",
        "2019/./raw/**",
    ] {
        assert!(left_out(pattern, "/photos/2019/raw/a.arw"), "{pattern}");
        assert!(folder_left_out(pattern, "/photos/2019/raw"), "{pattern}");
        assert!(!left_out(pattern, "/photos/2019/a.arw"), "{pattern}");
        // It is still matched from the source.
        assert!(
            !left_out(pattern, "/photos/old/2019/raw/a.arw"),
            "{pattern}"
        );
    }
    // The `/` at the end still matches folders only.
    assert!(left_out("2019//raw", "/photos/2019/raw"));
    assert!(!left_out("2019//raw//", "/photos/2019/raw"));
    // A name that starts with full stops is no `.` or `..` part.
    assert!(left_out("2019//.raw", "/photos/2019/.raw/a.arw"));
    assert!(!left_out("2019//.raw", "/photos/2019/raw/a.arw"));
    assert!(left_out("2019/..raw", "/photos/2019/..raw/a.arw"));
}

/// `cache//` is `cache/`, which is a name and not a path.
#[test]
fn a_repeated_separator_at_the_end_leaves_a_name_a_name() {
    assert!(left_out("cache//", "/photos/x/cache/a.jpg"));
    assert!(!left_out("cache//", "/photos/x/cache"));
}

/// Taken as it is written it would match nothing, and the files would be imported.
#[test]
fn a_parent_in_a_relative_pattern_is_refused() {
    for pattern in [
        "..",
        "../",
        "../raw",
        "./../raw",
        "2019/x/../raw",
        "2019//..",
        "*/../raw",
    ] {
        let error = Exclusions::new(&["*.mov", pattern]).unwrap_err();
        assert_eq!(error.pattern, pattern);
        assert!(error.reason.contains("`..`"), "{}", error.reason);
    }
}

/// `std::path::absolute` keeps two `/` at the start of a path.
#[cfg(unix)]
#[test]
fn a_source_written_with_repeated_separators_matches_the_plain_pattern() {
    for source in ["//photos", "/photos//", "/./photos"] {
        let within = Exclusions::new(&["/photos/sub"])
            .unwrap()
            .within(&[source.into()]);
        let file = Path::new(source).join("sub/a.jpg");
        assert!(within.excludes(&file), "{source}");
    }
}

/// The parent of a link to a folder is not the folder the link is in.
#[cfg(unix)]
#[test]
fn a_parent_behind_a_link_is_that_of_its_target() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("disk/deep")).unwrap();
    std::os::unix::fs::symlink(root.join("disk/deep"), root.join("link")).unwrap();

    let source = root.join("link/../photos");
    let left_out = |pattern: PathBuf| {
        let exclusions = Exclusions::new(&[pattern.to_str().unwrap()]).unwrap();
        let within = exclusions.within(std::slice::from_ref(&source));
        within.excludes(&source.join("a.jpg"))
    };
    assert!(left_out(root.join("disk/photos")));
    assert!(!left_out(root.join("photos")));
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
    for pattern in ["[a", "", "/", ".", "./", "././", ".//"] {
        let error = Exclusions::new(&["*.mov", pattern]).unwrap_err();
        assert_eq!(error.pattern, pattern);
    }
}

#[cfg(unix)]
#[test]
fn a_pattern_that_comes_down_to_the_root_is_refused_as_the_root_is() {
    for pattern in ["//", "/.", "/./", "/..", "/photos/.."] {
        let error = Exclusions::new(&[pattern]).unwrap_err();
        assert_eq!(error.pattern, pattern);
    }
}

/// An absolute path is that of one folder, and another beside it can differ in the case alone.
#[test]
fn an_absolute_pattern_matches_the_case_exactly() {
    for (path, is_out) in [
        ("/drive/Takeout/a.jpg", true),
        ("/drive/takeout/a.jpg", false),
    ] {
        let exclusions = Exclusions::new(&["/drive/Takeout/"]).unwrap();
        let excluder = exclusions.within(&["/drive".into()]);
        assert_eq!(excluder.excludes(Path::new(path)), is_out, "{path}");
    }
    assert!(left_out("Takeout/", "/photos/takeout/a.jpg"));
}
