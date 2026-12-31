//! A library whose creation was cut off, and one that lost its config, through the real `capsule`
//! binary: what each command says, and the command that puts it right.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn capsule(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .output()
        .expect("run capsule")
}

fn succeeds(home: &Path, args: &[&str]) -> String {
    let out = capsule(home, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn refuses(home: &Path, args: &[&str]) -> String {
    let out = capsule(home, args);
    assert!(!out.status.success(), "{args:?} succeeded: {out:?}");
    assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every path under `folder`, with the bytes of each file.
fn content(folder: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).expect("read the folder") {
        let path = entry.expect("read the folder").path();
        if path.is_dir() {
            found.extend(content(&path));
        }
        found.push((path.clone(), std::fs::read(path).ok()));
    }
    found.sort();
    found
}

#[test]
fn a_library_whose_creation_was_cut_off_is_explained_and_left_alone() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("my library");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at, "--name", "Photos"]);
    for lost in ["version.cbor", "config.cbor"] {
        std::fs::remove_file(library.join(".library").join(lost)).unwrap();
    }

    let before = content(&library);
    for args in [
        &["library", "init", at, "--name", "Photos", "--json"][..],
        &["library", "info", at],
    ] {
        let said = refuses(home, args);
        assert!(said.contains("creation was cut off"), "{said}");
        assert!(said.contains("Nothing was imported"), "{said}");
        let next = format!("remove '{at}', then run `capsule library init '{at}' --name");
        assert!(said.contains(&next), "{said}");
    }
    assert_eq!(content(&library), before);

    std::fs::remove_dir_all(&library).unwrap();
    succeeds(home, &["library", "init", at, "--name", "Photos"]);
    let info = succeeds(home, &["library", "info", at]);
    assert!(info.contains("Photos"), "{info}");
}

#[test]
fn a_library_with_a_photo_and_no_version_file_is_not_to_be_deleted() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("library");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at]);
    std::fs::write(library.join("media/holiday.jpg"), b"kept").unwrap();
    std::fs::remove_file(library.join(".library/version.cbor")).unwrap();

    let before = content(&library);
    for args in [
        &["library", "init", at, "--json"][..],
        &["library", "info", at],
    ] {
        let said = refuses(home, args);
        assert!(said.contains("Do not delete anything"), "{said}");
        assert!(said.contains(".library/version.cbor"), "{said}");
    }
    assert_eq!(content(&library), before);
}

#[test]
fn a_lost_config_is_written_again_on_request() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("Holidays");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at, "--name", "Photos"]);
    std::fs::write(library.join("media/holiday.jpg"), b"kept").unwrap();
    let said = refuses(home, &["library", "repair-config", at]);
    assert!(said.contains("nothing to repair"), "{said}");

    std::fs::write(library.join(".library/config.cbor"), b"").unwrap();
    let said = refuses(home, &["library", "info", at]);
    assert!(said.contains("config.cbor is empty"), "{said}");
    assert!(said.contains("no photo is lost"), "{said}");
    assert!(said.contains("capsule library repair-config"), "{said}");

    let report = succeeds(home, &["library", "repair-config", at, "--json"]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["name"], "Holidays");
    assert_eq!(report["repaired"], true);
    let info = succeeds(home, &["library", "info", at]);
    assert!(info.contains("Holidays"), "{info}");
}
