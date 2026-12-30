//! A library whose making was cut off, and one that lost its config, through the real `capsule`
//! binary: what each command says, and the command that puts it right.

use std::path::Path;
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

#[test]
fn a_library_whose_making_was_cut_off_is_finished_by_init() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("my library");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at, "--name", "Photos"]);
    for lost in ["version.cbor", "config.cbor"] {
        std::fs::remove_file(library.join(".library").join(lost)).unwrap();
    }

    let said = refuses(home, &["library", "info", at]);
    assert!(said.contains("cut off"), "{said}");
    let command = format!("capsule library init '{at}' --name");
    assert!(said.contains(&command), "{said}");

    succeeds(home, &["library", "init", at, "--name", "Photos"]);
    let info = succeeds(home, &["library", "info", at]);
    assert!(info.contains("Photos"), "{info}");
    let said = refuses(home, &["library", "init", at, "--json"]);
    assert!(said.contains("already exists"), "{said}");
}

#[test]
fn a_folder_with_a_photo_in_it_is_not_taken_for_an_unfinished_library() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("library");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at]);
    std::fs::write(library.join("media/holiday.jpg"), b"kept").unwrap();
    std::fs::remove_file(library.join(".library/version.cbor")).unwrap();

    let said = refuses(home, &["library", "init", at, "--json"]);
    assert!(said.contains("holiday.jpg"), "{said}");
    assert!(said.contains("Nothing was changed"), "{said}");
    let said = refuses(home, &["library", "info", at]);
    assert!(said.contains(".library/version.cbor"), "{said}");
    assert_eq!(
        std::fs::read(library.join("media/holiday.jpg")).unwrap(),
        b"kept"
    );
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
