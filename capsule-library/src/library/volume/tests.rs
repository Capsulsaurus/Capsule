use super::faults::{BROKEN, FULL, fail, set_apart};
use super::*;

fn library() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".library")).unwrap();
    dir
}

/// A volume that takes the trial is not at fault, and nothing of the trial stays.
#[test]
fn a_volume_is_tried_by_a_write() {
    let dir = library();
    assert_eq!(trouble(dir.path()), None);
    let left = fs::read_dir(dir.path().join(".library")).unwrap().count();
    assert_eq!(left, 0);
    for (code, found) in [(FULL, Trouble::Full), (BROKEN, Trouble::Gone)] {
        fail(dir.path(), code, 0);
        assert_eq!(trouble(dir.path()), Some(found));
    }
}

/// The folder a volume was mounted on is empty once it is gone, and is not written to.
#[test]
fn an_empty_mount_point_is_a_library_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(trouble(dir.path()), Some(Trouble::Gone));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_refused_permission_says_nothing_of_the_volume() {
    assert_eq!(of(&ErrorKind::PermissionDenied.into()), None);
}

#[test]
fn a_full_volume_is_known_by_what_is_left_of_its_error() {
    let system = format!("write a.cbor: {}", io::Error::from_raw_os_error(FULL));
    let sqlite = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
    let sqlite = rusqlite::Error::SqliteFailure(sqlite, Some("database or disk is full".into()));
    assert!(says_full(&system) && says_full(&sqlite.to_string()));
    assert!(!says_full(
        &io::Error::from_raw_os_error(BROKEN).to_string()
    ));
}

/// The library's volume is tried before it is blamed, where the disk may be another.
#[test]
fn a_volume_with_room_is_not_blamed_for_a_full_disk() {
    let dir = library();
    set_apart(dir.path());
    let message = "database or disk is full";
    assert_eq!(trouble_of(dir.path(), message, 0), None);
    let told = elsewhere_full(dir.path(), message, 0).unwrap();
    assert!(told.contains("it is not known which"), "{told}");
    // More than any volume has left: what failed did not fit, though the trial does again.
    let full = Some(Trouble::Full);
    assert_eq!(trouble_of(dir.path(), message, u64::MAX), full);
    assert_eq!(elsewhere_full(dir.path(), message, u64::MAX), None);
    fail(dir.path(), FULL, 0);
    assert_eq!(trouble_of(dir.path(), message, 0), full);
}

/// What failed gave back what it took, so the trial finds room. No other disk can be the full one: a
/// write of Capsule's own was to the library, and so was that of SQLite where its temporary files are
/// on the same volume.
#[test]
fn another_disk_is_not_blamed_for_a_write_to_the_librarys() {
    let dir = library();
    crate::library::space::room::say(dir.path(), 8 << 30);
    let failed = io::Error::from_raw_os_error(FULL).to_string();
    let sqlite = "database or disk is full";
    let on_the_same = Some(dir.path());
    assert!(!may_be_elsewhere(dir.path(), sqlite, on_the_same));
    assert!(may_be_elsewhere(dir.path(), sqlite, None));
    assert!(!may_be_elsewhere(dir.path(), &failed, None));
    assert_eq!(trouble(dir.path()), None);
    assert_eq!(elsewhere_full(dir.path(), &failed, 0), None);
    let told = volume_failure(dir.path(), &failed).unwrap();
    assert!(
        told.contains("takes no more files, although it shows 8 GiB free"),
        "{told}"
    );
}

/// A variable of the environment that names a folder.
#[cfg(unix)]
type Variable<'a> = (&'a str, &'a Path);

/// SQLite's own variable comes first, and a folder that is missing is passed over, as SQLite does.
#[cfg(unix)]
#[test]
fn the_folder_of_temporary_files_is_the_one_sqlite_takes() {
    let (own, general) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (own, general) = (own.path(), general.path());
    let absent = own.join("absent");
    let cases: [(&[Variable<'_>], Option<&Path>); 6] = [
        (&[("TMPDIR", general), ("SQLITE_TMPDIR", own)], Some(own)),
        (&[("TMPDIR", general)], Some(general)),
        (
            &[("SQLITE_TMPDIR", &absent), ("TMPDIR", general)],
            Some(general),
        ),
        (&[("SQLITE_TMPDIR", &absent), ("TMPDIR", &absent)], None),
        // SQLite reads these on Windows only.
        (&[("TMP", general), ("TEMP", general)], None),
        (&[], None),
    ];
    for (set, expected) in cases {
        assert_eq!(
            temporary_files(among(set)).as_deref(),
            expected,
            "with {set:?}"
        );
    }
}

/// SQLite's message names no disk. The library's is blamed, though it takes the trial and shows room,
/// where the environment puts the temporary files on it too.
#[cfg(unix)]
#[test]
fn the_library_is_blamed_where_the_temporary_files_are_on_its_volume() {
    let dir = library();
    crate::library::space::room::say(dir.path(), 8 << 30);
    let found =
        |set: &[Variable<'_>]| trouble_given(dir.path(), "database or disk is full", 0, among(set));
    assert_eq!(found(&[("TMPDIR", dir.path())]), Some(Trouble::Full));
    assert_eq!(found(&[("TMPDIR", &dir.path().join("absent"))]), None);
    assert_eq!(found(&[]), None);
    set_apart(dir.path());
    assert_eq!(found(&[("TMPDIR", dir.path())]), None);
}

/// An environment that holds only the variables in `set`.
#[cfg(unix)]
fn among(set: &[Variable<'_>]) -> impl Fn(&'static str) -> Option<OsString> {
    |name| {
        let (_, folder) = set.iter().find(|(other, _)| *other == name)?;
        Some(folder.as_os_str().to_owned())
    }
}

#[test]
fn folders_of_one_volume_are_known_as_such() {
    let dir = library();
    let inner = dir.path().join(".library");
    assert!(is_same_volume(dir.path(), &inner));
    assert!(!is_same_volume(dir.path(), &dir.path().join("absent")));
    set_apart(dir.path());
    assert!(!is_same_volume(dir.path(), &inner));
}

/// The kernel's own file systems are never that of a library.
#[cfg(target_os = "linux")]
#[test]
fn folders_of_two_volumes_are_told_apart() {
    assert!(!is_same_volume(library().path(), Path::new("/proc")));
}

/// The folder of temporary files is named only when its volume is full itself.
#[test]
fn only_a_disk_that_is_full_is_named_as_full() {
    let message = "database or disk is full";
    let folder = tempfile::tempdir().unwrap();
    let name = folder.path().display().to_string();
    for told in [
        full_elsewhere(message, Some(folder.path())),
        full_elsewhere(message, None),
    ] {
        assert!(
            told.contains("It may be") && !told.contains(&name),
            "{told}"
        );
    }
    fail(folder.path(), FULL, 0);
    let told = full_elsewhere(message, Some(folder.path()));
    assert!(told.contains("the disk for temporary files is full") && told.contains(&name));
}

#[test]
fn what_is_wrong_with_a_librarys_disk_is_said_plainly() {
    let dir = library();
    let failed = format!("CBOR error: {}", io::Error::from_raw_os_error(FULL));
    fail(dir.path(), FULL, 0);
    crate::library::space::room::say(dir.path(), 8 << 10);
    let told = volume_failure(dir.path(), &failed).unwrap();
    assert!(
        told.contains("is full") && told.contains("Free at least 256 MiB"),
        "{told}"
    );
    fail(dir.path(), BROKEN, 0);
    let told = volume_failure(dir.path(), "disk I/O error").unwrap();
    assert!(told.contains("cannot be read or written"), "{told}");
    assert_eq!(volume_failure(dir.path(), "wrong passphrase"), None);
    let nothing = tempfile::tempdir().unwrap();
    assert_eq!(volume_failure(nothing.path(), &failed), None);
}

/// The message of SQLite says nothing of a full disk, and the free bytes nothing of the inodes.
#[test]
fn a_disk_that_takes_no_new_files_is_not_told_to_be_short_of_space() {
    let dir = library();
    let message = "database error: unable to open database file";
    assert_eq!(volume_failure(dir.path(), message), None);
    fail(dir.path(), FULL, 0);
    let told = volume_failure(dir.path(), message).unwrap();
    assert!(
        told.contains("takes no more files") && told.contains("inodes"),
        "{told}"
    );
    assert!(!told.contains("Free at least"), "{told}");
    crate::library::space::room::say(dir.path(), 8 << 10);
    let told = volume_failure(dir.path(), message).unwrap();
    assert!(told.contains("is full, with 8 KiB free"), "{told}");
}
