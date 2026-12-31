use std::fs;

use tempfile::TempDir;

use super::*;

/// A folder with a source `photos` and a library `library`.
fn folder() -> TempDir {
    let dir = tempfile::tempdir().expect("a folder");
    fs::create_dir(dir.path().join("photos")).expect("a source");
    capsule_library::library::init_library(&dir.path().join("library"), "test").expect("a library");
    dir
}

fn refused(sources: &[PathBuf], library: &Path, relocates: bool) -> Failure {
    let error = check(sources, library, relocates).expect_err("a path is wrong");
    Failure::of(&error)
}

#[test]
fn right_paths_pass() {
    let dir = folder();
    let photos = dir.path().join("photos");
    let library = dir.path().join("library");
    for relocates in [false, cfg!(unix)] {
        check(std::slice::from_ref(&photos), &library, relocates).expect("nothing is wrong");
    }
}

/// Issue #2106: the message named one path without what it was meant as, and only the first.
#[test]
fn every_wrong_path_is_named_with_what_it_was_taken_as() {
    let dir = folder();
    let at = |name: &str| dir.path().join(name);
    let sources = [at("incoming"), at("photos"), at("photos 2")];
    let failure = refused(&sources, &at("libary"), true);
    assert_eq!(failure.kind, Kind::Usage);
    let lines: Vec<&str> = failure.message.lines().collect();
    assert_eq!(lines[0], "Nothing was imported, because 3 paths are wrong:");
    let nothing = "there is nothing at this path";
    let source = |name: &str| {
        let path = at(name);
        format!(
            "  \"{}\" (taken as a folder or file to import): {nothing}",
            path.display()
        )
    };
    assert_eq!(lines[1], source("incoming"));
    assert_eq!(lines[2], source("photos 2"));
    let library = at("libary");
    let library = library.display();
    assert_eq!(
        lines[3],
        format!("  \"{library}\" (taken as the library): {nothing}")
    );
    assert!(
        lines[4].starts_with("You gave 3 paths to import: \""),
        "{}",
        lines[4]
    );
    assert!(lines[5].contains("Check the spelling"), "{}", lines[5]);
    assert!(lines[5].contains("`capsule library init "), "{}", lines[5]);

    let details = failure.details.expect("fields for a script");
    assert_eq!(details["paths"].as_array().unwrap().len(), 3);
    assert_eq!(details["paths"][0]["given_as"], "source");
    assert_eq!(details["paths"][0]["problem"], "not_found");
    assert_eq!(details["paths"][0]["path"], text(&at("incoming")));
    assert_eq!(details["paths"][2]["given_as"], "library");
    assert_eq!(details["sources"].as_array().unwrap().len(), 3);
    assert_eq!(details["library"], text(&at("libary")));
}

#[test]
fn a_relative_path_is_given_in_full_too() {
    let dir = folder();
    let failure = refused(
        &["no such folder".into()],
        &dir.path().join("library"),
        false,
    );
    let full = std::path::absolute("no such folder").unwrap();
    assert!(
        failure
            .message
            .contains(&format!("In full it is \"{}\"", full.display())),
        "{}",
        failure.message
    );
    assert!(
        !failure.message.contains("You gave"),
        "one source needs no list"
    );
}

#[test]
fn a_folder_that_is_no_library_is_named_as_that() {
    let dir = folder();
    let photos = dir.path().join("photos");
    let failure = refused(std::slice::from_ref(&photos), &photos, false);
    assert!(
        failure
            .message
            .contains("there is no Capsule library in it")
    );
    assert_eq!(
        failure.details.unwrap()["paths"][0]["problem"],
        "not_a_library"
    );
}

#[cfg(unix)]
#[test]
fn a_link_that_leads_nowhere_is_named_as_that() {
    let dir = folder();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
    let failure = refused(&[link], &dir.path().join("library"), false);
    assert!(failure.message.contains("a link that leads nowhere"));
}

#[cfg(unix)]
#[test]
fn a_source_that_is_no_file_and_no_folder_is_named_as_that() {
    let dir = folder();
    let socket = dir.path().join("p.jpg");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let failure = refused(&[socket], &dir.path().join("library"), false);
    assert!(failure.message.contains("neither a file nor a folder"));
    assert_eq!(
        failure.details.unwrap()["paths"][0]["problem"],
        "not_a_file"
    );
}

/// What `--relocate` cannot take is asked of each source, and an import that copies is not asked.
#[cfg(unix)]
#[test]
fn each_source_that_cannot_be_relocated_is_named() {
    let dir = folder();
    let library = dir.path().join("library");
    let inside = library.join("media");
    let sources = [dir.path().to_path_buf(), dir.path().join("photos"), inside];
    check(&sources, &library, false).expect("a copy takes them");
    let failure = refused(&sources, &library, true);
    let details = failure.details.unwrap();
    let problems = details["paths"].as_array().unwrap().iter();
    let problems: Vec<_> = problems
        .map(|path| path["problem"].as_str().unwrap())
        .collect();
    assert_eq!(problems, ["overlaps_library", "overlaps_library"]);
    assert!(failure.message.contains("contains it or lies in it"));
    assert!(failure.message.contains("a library that are apart"));
}

#[test]
fn a_look_without_a_library_names_each_wrong_path_too() {
    let dir = folder();
    let at = |name: &str| dir.path().join(name);
    check_sources(&[at("photos")]).expect("nothing is wrong");
    let error = check_sources(&[at("photos"), at("incoming")]).expect_err("a path is wrong");
    let failure = Failure::of(&error);
    assert_eq!(failure.kind, Kind::Usage);
    let expected = format!(
        "Nothing was looked at, because a path is wrong:\n  \"{}\"",
        at("incoming").display()
    );
    assert!(
        failure.message.starts_with(&expected),
        "{}",
        failure.message
    );
}
