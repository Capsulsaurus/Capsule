//! `capsule library check` over a library that somebody damaged by hand, by spawning the `capsule`
//! binary: files renamed, moved, swapped and deleted. There is no server and no login in any of it.
//!
//! Every test ends by looking at the files themselves, because the report is what is being tested.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::Workspace;
use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

const PASSPHRASE: &str = "library-damage-passphrase";

const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A library of two photos of one size, with nothing else on the machine.
struct Fixture {
    scratch: TempDir,
    ids: [Uuid; 2],
    places: [PathBuf; 2],
}

/// The bytes of the photo number `n`.
fn photo(n: usize) -> Vec<u8> {
    format!("\u{0}not a real picture, number {n}").into_bytes()
}

impl Fixture {
    fn new() -> Self {
        let scratch = TempDir::new().expect("a scratch folder");
        let library = scratch.path().join("library");
        std::fs::create_dir(scratch.path().join("source")).expect("a source folder");
        let mut ws = {
            capsule_library::library::init_library(&library, "Damage")
                .expect("init")
                .close()
                .expect("close");
            Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open")
        };
        let album = ws.create_album("Trip").expect("an album");
        let ids = [0, 1].map(|n| {
            let file = scratch.path().join("source").join(format!("photo-{n}.jpg"));
            std::fs::write(&file, photo(n)).expect("a photo");
            ws.import_asset(album, &file).expect("import")
        });
        let places = ids.map(|id| ws.original_path(&id).expect("its original"));
        Self {
            scratch,
            ids,
            places,
        }
    }

    fn library(&self) -> PathBuf {
        self.scratch.path().join("library")
    }

    fn spawn(&self, args: &[&str]) -> Output {
        let home = self.scratch.path().join("home");
        let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
            .args(args)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "off")
            .env("LC_ALL", "en_US.UTF-8")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn capsule");
        // A command that asks for no passphrase may have closed the pipe.
        let _ = writeln!(child.stdin.as_mut().expect("stdin"), "{PASSPHRASE}");
        child.wait_with_output().expect("wait for capsule")
    }

    /// `capsule library check` with `extra`: whether it exited with 0, and what it printed.
    fn check(&self, extra: &[&str]) -> (bool, String) {
        let library = self.library();
        let mut args = vec!["library", "check", "--library"];
        args.push(library.to_str().expect("UTF-8"));
        args.push("--passphrase-stdin");
        args.extend_from_slice(extra);
        let out = self.spawn(&args);
        (
            out.status.success(),
            String::from_utf8(out.stdout).expect("UTF-8"),
        )
    }

    /// `capsule import` of the source with `extra`: its exit code, and what it printed.
    fn import(&self, extra: &[&str]) -> (Option<i32>, String) {
        let (source, library) = (self.scratch.path().join("source"), self.library());
        let mut args = vec!["import", source.to_str().expect("UTF-8")];
        args.extend([
            "--library",
            library.to_str().expect("UTF-8"),
            "--passphrase-stdin",
        ]);
        args.extend_from_slice(extra);
        let out = self.spawn(&args);
        let mut shown = String::from_utf8(out.stdout).expect("UTF-8");
        if !extra.contains(&"--json") {
            // The line of each file is progress.
            shown.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        (out.status.code(), shown)
    }

    fn check_json(&self, extra: &[&str]) -> (bool, Value) {
        let (ok, stdout) = self.check(&[extra, &["--json"]].concat());
        (ok, serde_json::from_str(&stdout).expect("one document"))
    }

    /// A file that belongs to the first photo.
    fn record(&self, ending: &str) -> PathBuf {
        self.places[0].with_file_name(format!("{}.{ending}", self.ids[0].simple()))
    }

    /// Both photos are where they belong, and a check of every byte finds nothing. Another repair
    /// changes no file.
    fn assert_sound(&self) {
        for (n, place) in self.places.iter().enumerate() {
            assert_eq!(std::fs::read(place).expect("the original"), photo(n));
        }
        let before = files(&self.library());
        let (ok, report) = self.check_json(&["--content", "--repair"]);
        assert!(ok, "{report:#}");
        assert_eq!(report["findings"], Value::Array(vec![]));
        assert_eq!(files(&self.library()), before);
    }
}

/// Every file of a library that a repair may touch, with its bytes.
fn files(library: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![library.join("media"), library.join(".library/quarantine")];
    while let Some(folder) = folders.pop() {
        // Nothing was set aside yet when there is no quarantine.
        for entry in std::fs::read_dir(folder).into_iter().flatten() {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("read");
                found.insert(path, bytes);
            }
        }
    }
    found
}

#[test]
fn a_renamed_original_is_named_and_then_renamed_back() {
    let fx = Fixture::new();
    let renamed = fx.places[0].with_file_name("holiday.png");
    std::fs::rename(&fx.places[0], &renamed).expect("rename");

    let (ok, shown) = fx.check(&[]);
    assert!(!ok);
    assert!(shown.contains("imported as photo-0.jpg"), "{shown}");
    let place = format!("It is not lost: it was found at {}", renamed.display());
    assert!(shown.contains(&place), "{shown}");
    assert!(!shown.contains("ONLY COPY"), "{shown}");
    assert!(!shown.contains("belong to no photo"), "{shown}");
    assert!(renamed.exists(), "only --repair changes something");

    let (ok, shown) = fx.check(&["--repair"]);
    assert!(ok, "{shown}");
    assert!(!renamed.exists());
    fx.assert_sound();
}

#[test]
fn an_original_moved_to_another_month_is_moved_back() {
    let fx = Fixture::new();
    let month = fx.library().join("media/1999/1999-12");
    std::fs::create_dir_all(&month).expect("a month");
    let moved = month.join(fx.places[0].file_name().expect("a name"));
    std::fs::rename(&fx.places[0], &moved).expect("move");
    let (ok, report) = fx.check_json(&["--repair"]);
    assert!(ok, "{report:#}");
    assert_eq!(
        report["findings"][0]["found_at"],
        moved.to_str().expect("UTF-8")
    );
    fx.assert_sound();
}

#[test]
fn two_swapped_originals_get_their_own_names_back() {
    let fx = Fixture::new();
    std::fs::write(&fx.places[0], photo(1)).expect("swap");
    std::fs::write(&fx.places[1], photo(0)).expect("swap");
    let (ok, report) = fx.check_json(&["--content", "--repair"]);
    assert!(ok, "{report:#}");
    assert_eq!(report["findings"].as_array().map(Vec::len), Some(2));
    fx.assert_sound();
}

/// A file that belongs to nothing is listed, is no damage, and is still there after a repair.
#[test]
fn a_file_that_belongs_to_nothing_is_listed_and_stays() {
    let fx = Fixture::new();
    let stray = fx.places[0].with_file_name("notes.txt");
    std::fs::write(&stray, b"mine").expect("a stray");
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(ok, "{shown}");
    assert!(
        shown.contains("1 file(s)") && shown.contains("notes.txt"),
        "{shown}"
    );
    assert_eq!(std::fs::read(&stray).expect("it stays"), b"mine");
    let (_, report) = fx.check_json(&[]);
    assert_eq!(report["strays"][0]["path"], stray.to_str().expect("UTF-8"));
    assert_eq!(report["strays"][0]["bytes"], 4);
}

#[test]
fn a_lost_metadata_file_is_reported() {
    let fx = Fixture::new();
    let lost = fx.record("metadata.bin");
    std::fs::remove_file(&lost).expect("delete");
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(!ok);
    assert!(
        shown.contains("the encrypted copy of its information is missing"),
        "{shown}"
    );
    assert!(shown.contains(lost.to_str().expect("UTF-8")), "{shown}");
    assert!(
        !shown.contains("HIDDEN"),
        "the photo is still shown: {shown}"
    );
}

/// The history cannot be made again: the report names the file, what is lost with it and which photo
/// stays hidden, and nothing is touched.
#[test]
fn a_photo_without_its_history_is_named_as_hidden() {
    let fx = Fixture::new();
    let lost = fx.record("provenance.cbor");
    let kept = std::fs::read(&lost).expect("the history");
    std::fs::remove_file(&lost).expect("delete");
    let before = files(&fx.library());
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(!ok);
    for part in [
        "DAMAGED, HIDDEN",
        "imported as photo-0.jpg",
        "whether it was in the trash",
        "1 photo(s) are not shown in Capsule",
        lost.to_str().expect("UTF-8"),
    ] {
        assert!(shown.contains(part), "{part} is not in: {shown}");
    }
    assert_eq!(files(&fx.library()), before);
    let (_, report) = fx.check_json(&[]);
    assert_eq!(report["findings"][0]["hidden"], true);
    std::fs::write(&lost, kept).expect("put it back");
    fx.assert_sound();
}

/// A photo that opens only once its sidecar is rebuilt has its renamed original found in the same run.
#[test]
fn a_lost_sidecar_and_a_renamed_original_are_repaired_in_one_run() {
    let fx = Fixture::new();
    std::fs::remove_file(fx.record("sidecar.cbor")).expect("delete");
    std::fs::rename(&fx.places[0], fx.places[0].with_file_name("holiday.png")).expect("rename");
    let (ok, report) = fx.check_json(&["--repair"]);
    assert!(ok, "{report:#}");
    fx.assert_sound();
}

/// The folder holds one of the two under another name. It is copied in, the damaged file is kept, and
/// only the other is said to be lost.
#[test]
fn lost_originals_come_back_from_another_folder() {
    let fx = Fixture::new();
    let disk = fx.scratch.path().join("old disk");
    std::fs::create_dir_all(disk.join("2019")).expect("a folder");
    let copy = disk.join("2019").join("IMG_0001");
    std::fs::write(&copy, photo(0)).expect("a copy");
    std::fs::write(&fx.places[0], b"damaged").expect("damage");
    std::fs::remove_file(&fx.places[1]).expect("delete");
    let from = disk.to_str().expect("UTF-8");

    let (ok, shown) = fx.check(&["--content"]);
    assert!(!ok);
    assert!(shown.contains("--repair --from <FOLDER>"), "{shown}");

    let (ok, shown) = fx.check(&["--content", "--repair", "--from", from]);
    assert!(!ok);
    assert!(shown.contains("IMG_0001"), "{shown}");
    assert_eq!(shown.matches("ONLY COPY").count(), 1, "{shown}");
    assert_eq!(std::fs::read(&fx.places[0]).expect("restored"), photo(0));
    assert_eq!(std::fs::read(&copy).expect("only read"), photo(0));
    let kept = files(&fx.library());
    assert!(kept.values().any(|bytes| bytes == b"damaged"));

    std::fs::write(disk.join("other.bin"), photo(1)).expect("a copy");
    let (ok, shown) = fx.check(&["--repair", "--from", from]);
    assert!(ok, "{shown}");
    fx.assert_sound();
}

#[test]
fn a_folder_that_is_not_there_is_a_usage_error() {
    let fx = Fixture::new();
    let (ok, shown) = fx.check(&["--repair", "--from", "/nowhere/at/all"]);
    assert!(!ok && shown.is_empty(), "{shown}");
    let (ok, shown) = fx.check(&["--from", "/"]);
    assert!(!ok && shown.is_empty(), "--from needs --repair: {shown}");
}

/// Without the index folder, a check says what to run, and that brings every photo back.
#[test]
fn a_missing_index_folder_names_the_command_that_rebuilds_it() {
    let fx = Fixture::new();
    std::fs::remove_dir_all(fx.library().join("index")).expect("delete");
    let library = fx.library();
    let library = library.to_str().expect("UTF-8");
    let args = [
        "library",
        "check",
        "--library",
        library,
        "--passphrase-stdin",
    ];
    let out = fx.spawn(&args);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    let command = format!("capsule library rebuild {library}");
    assert!(said.contains(&command), "{said}");
    assert!(!said.contains("database"), "{said}");

    let out = fx.spawn(&["library", "rebuild", library]);
    assert!(out.status.success(), "{out:?}");
    fx.assert_sound();
}

/// A renamed month's folder: one line for all its photos, none of them called lost, and `--from` a
/// folder with copies brings no second originals.
#[test]
fn a_renamed_month_folder_is_named_once_and_left() {
    let fx = Fixture::new();
    let month = fx.places[0].parent().expect("a month").to_path_buf();
    let renamed = month.with_file_name("holiday");
    std::fs::rename(&month, &renamed).expect("rename");
    let source = fx.scratch.path().join("source");
    let before = files(&fx.library());
    let (ok, shown) = fx.check(&["--repair", "--from", source.to_str().expect("UTF-8")]);
    assert!(!ok);
    assert_eq!(shown.matches("MISPLACED").count(), 1, "{shown}");
    assert!(shown.contains("2 photo(s)"), "{shown}");
    assert!(shown.contains(renamed.to_str().expect("UTF-8")), "{shown}");
    assert!(shown.contains(month.to_str().expect("UTF-8")), "{shown}");
    assert!(!shown.contains("ONLY COPY") && !shown.contains("belong to no photo"));
    assert_eq!(files(&fx.library()), before);
    std::fs::rename(&renamed, &month).expect("rename back");
    fx.assert_sound();
}

/// The same for a month of labelled photos that got the name of another month: one advice, to move the
/// folder back, and all is well after that.
#[test]
fn a_month_of_labelled_photos_goes_back_whole() {
    let fx = Fixture::new();
    let mut ws = Workspace::open(&fx.library(), PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    ws.tag_add(&fx.ids[0], "coast").expect("a label");
    drop(ws);
    let month = fx.places[0].parent().expect("a month").to_path_buf();
    let renamed = fx.library().join("media/1999/1999-12");
    std::fs::create_dir_all(renamed.parent().expect("a year")).expect("a folder");
    std::fs::rename(&month, &renamed).expect("rename");
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(!ok);
    assert_eq!(shown.matches("MISPLACED").count(), 1, "{shown}");
    assert!(
        shown.contains("2 photo(s) are in the wrong folder"),
        "{shown}"
    );
    assert!(shown.contains("Move or rename the folder back"), "{shown}");
    assert!(!shown.contains("Do not move or rename"), "{shown}");
    std::fs::rename(&renamed, &month).expect("rename back");
    fx.assert_sound();
}

/// What failed on this device is the reason that is shown, not that nobody is signed in.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_written_is_the_reason_given() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fixture::new();
    let month = fx.places[0].parent().expect("a month");
    std::fs::rename(&fx.places[0], month.join("holiday.png")).expect("rename");
    let mode = |mode| {
        std::fs::set_permissions(month, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    mode(0o555);
    let can_write = std::fs::write(month.join("probe"), b"").is_ok();
    let (ok, shown) = fx.check(&["--repair"]);
    mode(0o755);
    if can_write {
        return; // The superuser writes everywhere.
    }
    assert!(!ok);
    assert!(shown.contains("not repaired: "), "{shown}");
    assert!(!shown.contains("auth login"), "{shown}");
    let (ok, _) = fx.check(&["--repair"]);
    assert!(ok);
    fx.assert_sound();
}

/// A folder that cannot be read fails the run and is named, and the rest of the report is given.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_read_fails_the_run() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fixture::new();
    let closed = fx.library().join("media/1999");
    std::fs::create_dir(&closed).expect("a folder");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let is_open = std::fs::read_dir(&closed).is_ok();
    // Its records may be in there, so it is not set aside.
    let lone = fx.places[0].with_file_name(format!("{}.jpg", Uuid::now_v7().simple()));
    std::fs::write(&lone, b"whose?").expect("an original");
    let (ok, shown) = fx.check(&["--repair"]);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    if is_open {
        return; // The superuser reads everything.
    }
    assert!(!ok);
    assert!(shown.contains("2 photo(s) checked"), "{shown}");
    let line = format!("COULD NOT BE READ: {}", closed.display());
    assert!(shown.contains(&line), "{shown}");
    std::fs::remove_file(&lone).expect("it was left");
    fx.assert_sound();
}

#[test]
fn the_library_itself_is_no_folder_to_copy_from() {
    let fx = Fixture::new();
    let media = fx.library().join("media");
    for from in [media.as_path(), fx.scratch.path()] {
        let from = from.to_str().expect("UTF-8");
        let (ok, shown) = fx.check(&["--repair", "--from", from]);
        assert!(!ok && shown.is_empty(), "{shown}");
    }
}

/// A photo in a folder that was renamed is still shown, and no command changes or deletes it: each says
/// which folder to move back. `trash empty` says that it failed, and the original stays.
#[test]
fn a_photo_in_a_renamed_folder_is_not_changed_or_deleted() {
    let fx = Fixture::new();
    let (library, id) = (fx.library(), fx.ids[0].to_string());
    let library = library.to_str().expect("UTF-8");
    let run = |args: &[&str]| {
        let out = fx.spawn(&[args, &["--library", library, "--passphrase-stdin"]].concat());
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8(said).expect("UTF-8"),
        )
    };
    let (ok, said) = run(&["trash", "delete", "--asset", &id]);
    assert!(ok, "{said}");
    let month = fx.places[0].parent().expect("a month").to_path_buf();
    let renamed = month.with_file_name("holiday");
    std::fs::rename(&month, &renamed).expect("rename");
    let before = files(&fx.library().join("media"));

    let other = fx.ids[1].to_string();
    for args in [
        vec!["trash", "delete", "--asset", other.as_str()],
        vec!["trash", "restore", "--asset", id.as_str()],
        vec!["trash", "empty", "--yes"],
    ] {
        let (ok, said) = run(&args);
        assert!(!ok, "{args:?}: {said}");
        for folder in [&renamed, &month] {
            let folder = folder.to_str().expect("UTF-8");
            assert!(said.contains(folder), "{args:?}: {said}");
        }
    }
    assert_eq!(files(&fx.library().join("media")), before);
    std::fs::rename(&renamed, &month).expect("rename back");
    let (ok, said) = run(&["trash", "empty", "--yes"]);
    assert!(ok, "{said}");
    assert!(!fx.places[0].exists() && fx.places[1].exists());
}

/// Two sets of one photo: the check says so and which history is longer, and never to move one onto the
/// other.
#[test]
fn two_sets_of_a_photo_are_never_sent_onto_each_other() {
    let fx = Fixture::new();
    let month = fx.places[0].parent().expect("a month").to_path_buf();
    let copy = fx.library().join("media/copy");
    std::fs::create_dir(&copy).expect("a folder");
    let mut set = files(&fx.library());
    set.retain(|path, _| path.parent() == Some(month.as_path()));
    for (from, bytes) in set {
        let name = from.file_name().expect("a name");
        std::fs::write(copy.join(name), bytes).expect("a copy");
    }
    let mut ws = Workspace::open(&fx.library(), PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    drop(ws.tag_add(&fx.ids[0], "coast").expect_err("two sets"));
    drop(ws);
    let before = files(&fx.library().join("media"));
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(!ok);
    assert_eq!(shown.matches("TWO SETS").count(), 1, "{shown}");
    assert!(shown.contains("2 photo(s)") && shown.contains("Neither set has a longer history"));
    assert!(
        shown.contains("Do not move one set onto the other"),
        "{shown}"
    );
    assert!(!shown.contains("MISPLACED"), "{shown}");
    assert_eq!(files(&fx.library().join("media")), before);
    std::fs::rename(&copy, fx.scratch.path().join("copy")).expect("move it out");
    fx.assert_sound();
}

/// A sealed file that is only in another folder is named with its place, and is not called lost.
#[test]
fn a_moved_metadata_file_is_named_and_not_called_lost() {
    let fx = Fixture::new();
    let record = fx.record("metadata.bin");
    let elsewhere = fx.library().join("media/1999/1999-12");
    std::fs::create_dir_all(&elsewhere).expect("a folder");
    let moved = elsewhere.join(record.file_name().expect("a name"));
    std::fs::rename(&record, &moved).expect("move");
    let (ok, shown) = fx.check(&[]);
    assert!(!ok);
    assert!(shown.contains(moved.to_str().expect("UTF-8")), "{shown}");
    assert!(!shown.contains("made again"), "{shown}");
    let (_, json) = fx.check_json(&[]);
    assert_eq!(json["findings"][0]["damage"], "misplaced");
    assert_eq!(
        json["findings"][0]["records"][0],
        moved
            .file_name()
            .and_then(|name| name.to_str())
            .expect("a name")
    );
    std::fs::rename(&moved, &record).expect("move back");
    fx.assert_sound();
}

/// A second copy of the sealed file alone: the report names both files and which one to keep, and calls
/// it no second set of the photo.
#[test]
fn a_copied_metadata_file_is_named_with_the_one_to_keep() {
    let fx = Fixture::new();
    let record = fx.record("metadata.bin");
    let elsewhere = fx.library().join("media/1999/1999-12");
    std::fs::create_dir_all(&elsewhere).expect("a folder");
    let copy = elsewhere.join(record.file_name().expect("a name"));
    std::fs::copy(&record, &copy).expect("copy");
    let (ok, shown) = fx.check(&[]);
    assert!(!ok);
    let keep = format!("Keep this one where it is: {}", record.display());
    assert!(shown.contains(&keep), "{shown}");
    assert!(shown.contains(copy.to_str().expect("UTF-8")), "{shown}");
    assert!(!shown.contains("TWO SETS"), "{shown}");
    std::fs::rename(&copy, fx.scratch.path().join("the-copy")).expect("move it out");
    fx.assert_sound();
}

/// What the check says to do about an original that is a dead link brings the photo back.
#[cfg(unix)]
#[test]
fn a_dead_link_is_replaced_from_a_copy_as_the_check_says() {
    let fx = Fixture::new();
    let place = &fx.places[0];
    std::fs::remove_file(place).expect("remove");
    std::os::unix::fs::symlink(fx.scratch.path().join("gone"), place).expect("a link");
    let source = fx.scratch.path().join("source");
    let source = source.to_str().expect("UTF-8");
    let (ok, shown) = fx.check(&["--repair", "--from", source]);
    assert!(
        !ok && shown.contains("move it out of the library's folder"),
        "{shown}"
    );
    std::fs::rename(place, fx.scratch.path().join("the-link")).expect("move it out");
    let (ok, shown) = fx.check(&["--repair", "--from", source]);
    assert!(ok, "{shown}");
    fx.assert_sound();
}

/// A photo in the trash that lost its files fails the check, which says that the photo itself is
/// missing. What is left of it brings it back, and a folder with a copy makes it whole.
#[test]
fn a_photo_in_the_trash_that_is_lost_fails_the_check() {
    let fx = Fixture::new();
    let mut ws = Workspace::open(&fx.library(), PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    ws.soft_delete(&fx.ids[0], 30).expect("trash");
    drop(ws);
    std::fs::remove_file(&fx.places[0]).expect("lose it");
    std::fs::remove_file(fx.record("sidecar.cbor")).expect("lose it");
    let (ok, shown) = fx.check(&[]);
    assert!(!ok, "{shown}");
    for part in [
        "the photo itself is missing",
        "THIS MAY HAVE BEEN THE ONLY COPY",
        "--repair",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    let source = fx.scratch.path().join("source");
    let (ok, shown) = fx.check(&["--repair", "--from", source.to_str().expect("UTF-8")]);
    assert!(ok, "{shown}");
    assert_eq!(std::fs::read(&fx.places[0]).expect("it is back"), photo(0));

    // With nothing but its history left, nobody can know the photo by its content.
    for ending in ["jpg", "sidecar.cbor", "metadata.bin"] {
        std::fs::remove_file(fx.record(ending)).expect("lose it");
    }
    let (ok, shown) = fx.check(&["--repair"]);
    assert!(!ok, "{shown}");
    assert!(shown.contains("the photo itself is missing"), "{shown}");
    for wrong in ["The photo is still there", "<FOLDER>"] {
        assert!(!shown.contains(wrong), "{wrong}: {shown}");
    }
}

/// A record that is left of a lost photo does not hide the loss.
#[test]
fn a_photo_of_which_only_its_metadata_is_left_fails_the_check() {
    let fx = Fixture::new();
    for ending in ["jpg", "sidecar.cbor", "provenance.cbor"] {
        std::fs::remove_file(fx.record(ending)).expect("lose it");
    }
    let (ok, shown) = fx.check(&[]);
    assert!(!ok, "{shown}");
    for part in [
        "Capsule knows this photo",
        "library quarantine",
        "import it again",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }

    // As it says.
    let (_, shown) = fx.import(&["--dry-run"]);
    assert!(
        shown.contains("  1 photo that the library has lost would come in as a new one"),
        "{shown}"
    );
    let (code, shown) = fx.import(&[]);
    assert_eq!(code, Some(0), "{shown}");
    assert!(
        shown.contains("  1 file was imported")
            && shown.contains("  1 photo that the library had lost came in as a new one")
            && shown.contains("  1 is a byte-for-byte copy"),
        "{shown}"
    );
    let (ok, report) = fx.check_json(&["--content"]);
    assert!(ok, "{report}");
    assert_eq!(report["assets"], 2, "{report}");
}

/// Issue #2109: an import called the source of a lost original a duplicate, and whoever then clears
/// the source deletes the last copy.
#[test]
fn an_import_puts_a_lost_original_back_and_never_calls_its_source_a_duplicate() {
    let fx = Fixture::new();
    std::fs::remove_file(&fx.places[0]).expect("lose it");
    let (code, shown) = fx.import(&["--dry-run"]);
    assert_eq!(code, Some(0), "{shown}");
    assert!(
        shown.contains("photo-0.jpg (the library has lost its original of this photo")
            && shown.contains("  1 original that the library has lost would be put back"),
        "{shown}"
    );
    assert!(!fx.places[0].exists());

    let (code, shown) = fx.import(&["--json"]);
    assert_eq!(code, Some(0), "{shown}");
    let report: Value = serde_json::from_str(&shown).expect("one document");
    assert_eq!(
        (&report["originals_put_back"], &report["duplicates"]),
        (&1.into(), &1.into())
    );
    assert_eq!(report["outcomes"][0]["status"], "original_put_back");
    assert_eq!(report["outcomes"][0]["asset_id"], fx.ids[0].to_string());
    assert_eq!(std::fs::read(&fx.places[0]).expect("it is back"), photo(0));
    assert!(fx.scratch.path().join("source/photo-0.jpg").exists());
    assert!(fx.check(&["--content"]).0);
}

/// Issue #2145: a file whose photo is in the trash was called a duplicate like any other. Whoever clears
/// the source for that and then empties the trash deletes the last copy.
#[test]
fn an_import_says_that_the_copy_of_a_file_is_in_the_trash_and_leaves_the_file() {
    let fx = Fixture::new();
    let mut ws = Workspace::open(&fx.library(), PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    ws.soft_delete(&fx.ids[0], 30).expect("trash");
    drop(ws);
    let source = fx.scratch.path().join("source/photo-0.jpg");
    for extra in [&["--dry-run"][..], &[], &["--move"], &["--relocate"]] {
        let (code, shown) = fx.import(extra);
        assert_eq!(code, Some(0), "{extra:?}: {shown}");
        let of_the_file = |line: &&str| line.contains("photo-0.jpg (");
        let line = shown.lines().find(of_the_file).expect("a line of the file");
        assert!(line.contains("is in the trash"), "{extra:?}: {line}");
        let (plain, attention) = shown.split_once("Needs attention:").expect("a look");
        assert!(
            plain.contains("  1 is a byte-for-byte copy")
                && attention.contains("  1 has its copy in the library's trash")
                && attention.contains("source/photo-0.jpg"),
            "{extra:?}: {shown}"
        );
        assert_eq!(std::fs::read(&source).expect("the source"), photo(0));
    }
    for extra in [&["--dry-run", "--json"][..], &["--relocate", "--json"]] {
        let (_, shown) = fx.import(extra);
        let report: Value = serde_json::from_str(&shown).expect("one document");
        assert_eq!(
            (&report["duplicates_in_trash"], &report["duplicates"]),
            (&1.into(), &1.into())
        );
        let file = &report["outcomes"][0];
        assert_eq!(file["status"], "duplicate_in_trash", "{file}");
        assert_eq!(file["asset_id"], fx.ids[0].to_string());
        assert!(
            file["error"]
                .as_str()
                .expect("why")
                .contains("trash restore")
        );
    }
    let ws = Workspace::open(&fx.library(), PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    assert!(ws.is_trashed(&fx.ids[0]), "nothing takes it out");
    assert_eq!(ws.asset_ids().len(), 2);
}

/// Nothing says what the original was until the records are repaired, so the import fails that file
/// and gives the command, which works as it is printed.
#[test]
fn an_import_names_the_repair_of_a_lost_original_whose_records_are_damaged() {
    let fx = Fixture::new();
    std::fs::remove_file(&fx.places[0]).expect("lose it");
    std::fs::write(fx.record("sidecar.cbor"), b"rot").expect("damage it");
    let (code, shown) = fx.import(&[]);
    assert_eq!(code, Some(8), "{shown}");
    // The summary names the file again, by its path alone.
    let of_the_file = |line: &&str| line.starts_with('✗') && line.contains("photo-0.jpg");
    let line = shown.lines().find(of_the_file).expect("a line of the file");
    assert!(!line.contains("copy of what"), "{line}");
    let (_, command) = line.split_once("--repair --from ").expect(line);
    let folder = command.trim_end_matches(')').trim_matches('\'');
    assert_eq!(Path::new(folder), fx.scratch.path().join("source"));

    let (_, shown) = fx.check(&["--repair", "--from", folder]);
    assert_eq!(
        std::fs::read(&fx.places[0]).expect("it is back"),
        photo(0),
        "{shown}"
    );
    assert!(fx.check(&["--content"]).0);
}

/// A purge that does not find the thumbnails says so. Once they are there again, a check names them
/// and only a repair removes them.
#[test]
fn thumbnails_a_purge_did_not_find_are_named_and_go_with_a_repair() {
    let fx = Fixture::new();
    let library = fx.library();
    // Nobody can make a thumbnail of these photos. A record that cannot be read may name one.
    std::fs::write(fx.record("derivatives.cbor"), b"rot").expect("a record");
    let mut ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
    ws.soft_delete(&fx.ids[0], 30).expect("trash");
    drop(ws);
    let library_arg = library.to_str().expect("UTF-8");
    let output = fx.spawn(&[
        "trash",
        "empty",
        "--yes",
        "--library",
        library_arg,
        "--passphrase-stdin",
    ]);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(
        shown.contains("thumbnails of 1 of these") && shown.contains("check --repair"),
        "{shown}"
    );

    let folder = library.join("derivatives/1999");
    std::fs::create_dir_all(&folder).expect("a folder");
    let picture = |n: usize| folder.join(format!("{}.thumbnail.jpg", fx.ids[n].simple()));
    for n in [0, 1] {
        std::fs::write(picture(n), b"small").expect("a picture");
    }
    let (ok, shown) = fx.check(&[]);
    assert!(ok, "{shown}");
    assert!(
        shown.contains("1 thumbnail(s)") && shown.contains("--repair"),
        "{shown}"
    );
    assert!(picture(0).exists());
    let (ok, report) = fx.check_json(&["--repair"]);
    assert!(ok, "{report}");
    assert_eq!(report["purged_pictures_removed"], 1);
    let named = &report["purged_pictures"][0]["path"];
    assert_eq!(named, picture(0).to_str().expect("UTF-8"));
    assert!(!picture(0).exists() && picture(1).exists());
}
