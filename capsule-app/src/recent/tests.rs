use tempfile::TempDir;

use super::*;
use crate::testing::Scratch;

/// A list in a folder that is not there yet, and folders beside it.
fn list() -> (TempDir, Recent) {
    let scratch = TempDir::new().unwrap();
    let recent = Recent::new(scratch.path().join("data/recent-libraries.json"));
    (scratch, recent)
}

fn folder(scratch: &TempDir, name: &str) -> PathBuf {
    let path = scratch.path().join(name);
    fs::create_dir(&path).unwrap();
    path.canonicalize().unwrap()
}

fn listed(recent: &Recent) -> Vec<(Uuid, PathBuf)> {
    let libraries = recent.read().unwrap().libraries.into_iter();
    libraries.map(|e| (e.library_id, e.path)).collect()
}

#[test]
fn the_library_that_was_opened_last_is_first_and_each_is_there_once() {
    let (scratch, recent) = list();
    assert_eq!(recent.read().unwrap(), List::default());
    let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
    let (here, there) = (folder(&scratch, "One"), folder(&scratch, "Two"));
    recent.note(one, &here);
    recent.note(two, &there);
    assert_eq!(listed(&recent), [(two, there.clone()), (one, here.clone())]);
    recent.note(one, &here);
    assert_eq!(listed(&recent), [(one, here), (two, there)]);
    assert_eq!(recent.read().unwrap().libraries[0].name(), "One");
}

#[test]
fn a_library_that_was_moved_is_listed_where_it_was_opened_last() {
    let (scratch, recent) = list();
    let (one, other) = (Uuid::now_v7(), Uuid::now_v7());
    let (old, new) = (folder(&scratch, "Old"), folder(&scratch, "New"));
    recent.note(one, &old);
    recent.note(one, &new);
    assert_eq!(listed(&recent), [(one, new.clone())]);
    // Two disks can take turns at one place, and neither is lost from the list.
    recent.note(other, &new);
    assert_eq!(listed(&recent), [(other, new.clone()), (one, new)]);
}

#[test]
fn an_entry_says_whether_its_library_is_there() {
    let scratch = Scratch::new();
    drop(scratch.create());
    let root = scratch.library();
    let id = Workspace::library_id(&root).unwrap().unwrap();
    let entry = |library_id, path: &Path| Entry {
        library_id,
        path: path.to_owned(),
        unknown: Map::new(),
    };
    assert_eq!(entry(id, &root).look(), Place::Here);
    assert_eq!(entry(Uuid::now_v7(), &root).look(), Place::Another);

    let gone = scratch.path("gone");
    assert_eq!(entry(id, &gone).look(), Place::NotHere);
    assert!(!gone.exists(), "looking makes nothing");

    let unused = scratch.path("unused");
    fs::create_dir_all(unused.join(".library")).unwrap();
    assert_eq!(entry(id, &unused).look(), Place::NotHere);
    fs::write(unused.join(".library/version.cbor"), []).unwrap();
    assert_eq!(entry(id, &unused).look(), Place::Another);

    fs::write(root.join(".library/account.cbor"), b"no account").unwrap();
    assert_eq!(entry(id, &root).look(), Place::NotHere);
}

#[test]
fn a_library_is_taken_off_and_so_is_the_whole_list() {
    let (scratch, recent) = list();
    let ids = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    for (id, name) in ids.iter().zip(["One", "Two", "Three"]) {
        recent.note(*id, &folder(&scratch, name));
    }
    recent.open_last(true).unwrap();
    assert!(recent.remove(ids[1]).unwrap());
    assert!(!recent.remove(ids[1]).unwrap(), "it is off already");
    let left: Vec<_> = listed(&recent).into_iter().map(|(id, _)| id).collect();
    assert_eq!(left, [ids[2], ids[0]]);
    recent.clear().unwrap();
    assert!(listed(&recent).is_empty());
    assert!(recent.read().unwrap().opens_last, "the choice stays");
    assert!(scratch.path().join("One").exists(), "no library is touched");
}

#[test]
fn the_last_library_is_opened_at_start_only_where_that_is_chosen() {
    let (scratch, recent) = list();
    let (one, two) = (Uuid::now_v7(), Uuid::now_v7());
    recent.note(one, &folder(&scratch, "One"));
    recent.note(two, &folder(&scratch, "Two"));
    assert_eq!(recent.to_open(), None, "it is off until it is chosen");
    recent.open_last(true).unwrap();
    assert_eq!(recent.to_open().unwrap().library_id, two);
    recent.clear().unwrap();
    assert_eq!(recent.to_open(), None);
}

#[test]
fn a_list_that_is_switched_off_goes_and_takes_no_library() {
    let (scratch, recent) = list();
    let (id, path) = (Uuid::now_v7(), folder(&scratch, "One"));
    recent.note(id, &path);
    recent.keep(false).unwrap();
    assert!(listed(&recent).is_empty());
    recent.note(id, &path);
    assert!(listed(&recent).is_empty());
    let kept = fs::read_to_string(&recent.file).unwrap();
    assert!(!kept.contains("One"), "{kept}");
    recent.keep(true).unwrap();
    recent.note(id, &path);
    assert_eq!(listed(&recent), [(id, path)]);
}

#[test]
fn what_a_newer_version_wrote_is_kept_and_a_file_that_does_not_read_is_not_replaced() {
    let (scratch, recent) = list();
    let (id, path) = (Uuid::now_v7(), folder(&scratch, "One"));
    recent.note(id, &path);
    let mut newer: Value = serde_json::from_slice(&fs::read(&recent.file).unwrap()).unwrap();
    newer["later"] = 1.into();
    newer["libraries"][0]["pinned"] = true.into();
    fs::write(&recent.file, newer.to_string()).unwrap();
    recent.note(id, &path);
    let kept: Value = serde_json::from_slice(&fs::read(&recent.file).unwrap()).unwrap();
    assert_eq!(kept, newer);

    for broken in ["{\"libraries\":7}", "{"] {
        fs::write(&recent.file, broken).unwrap();
        recent.note(id, &path);
        assert!(recent.open_last(true).is_err());
        assert!(recent.remove(id).is_err());
        assert_eq!(recent.to_open(), None);
        assert_eq!(fs::read_to_string(&recent.file).unwrap(), broken);
        recent.clear().unwrap();
        assert_eq!(recent.read().unwrap(), List::default());
    }
}

#[test]
fn programs_that_note_at_the_same_time_lose_nothing() {
    let (scratch, recent) = list();
    let path = folder(&scratch, "One");
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..8 {
                    recent.note(Uuid::now_v7(), &path);
                }
            });
        }
    });
    assert_eq!(listed(&recent).len(), 64);
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_list() {
    use std::os::unix::fs::PermissionsExt as _;
    let (scratch, recent) = list();
    // What a killed run left, for everybody to read.
    fs::create_dir_all(recent.file.parent().unwrap()).unwrap();
    fs::write(tmp_path(&recent.file), b"old").unwrap();
    recent.note(Uuid::now_v7(), &folder(&scratch, "One"));
    let mode = fs::metadata(&recent.file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_folder_is_not_in_what_is_logged_of_an_entry() {
    let entry = Entry {
        library_id: Uuid::now_v7(),
        path: "/home/me/Secret".into(),
        unknown: Map::new(),
    };
    assert!(!format!("{entry:?}").contains("Secret"));
}
