//! `capsule library check` through the real binary, on a library that lost records whose loss damages
//! no photo: an import record, an album's document and the metadata of a creation.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;

const PASSPHRASE: &str = "lost-records-passphrase";

/// A token cost for the account the fixture seeds. The binary runs the cost the file records.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn capsule(home: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_capsule"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .env("LC_ALL", "en_US.UTF-8")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn capsule");
    let mut stdin = child.stdin.take().expect("stdin piped");
    // A command that asks for no passphrase may have closed the pipe.
    let _ = stdin.write_all(format!("{PASSPHRASE}\n").as_bytes());
    drop(stdin);
    child.wait_with_output().expect("wait for capsule")
}

fn succeeds(home: &Path, args: &[&str]) {
    let out = capsule(home, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// The exit status of a check of `library`, and what it says is lost.
fn check(home: &Path, library: &str) -> (Option<i32>, serde_json::Value) {
    let mut args = vec!["library", "check", "--json", "--library", library];
    args.push("--passphrase-stdin");
    let out = capsule(home, &args);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(report["findings"], serde_json::json!([]), "{report}");
    (out.status.code(), report["lost_records"].clone())
}

#[test]
fn a_check_names_each_record_that_was_deleted() {
    let scratch = TempDir::new().unwrap();
    let home = scratch.path();
    let library = home.join("library");
    let at = library.to_str().unwrap();
    succeeds(home, &["library", "init", at]);
    drop(Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("seed the account"));

    // A pair that becomes a stack, and a photo by itself.
    let photos = home.join("photos");
    std::fs::create_dir(&photos).unwrap();
    for name in ["pair.jpg", "pair.dng", "single.jpg"] {
        std::fs::write(photos.join(name), name).unwrap();
    }
    let from = photos.to_str().unwrap();
    let opened = ["--library", at, "--passphrase-stdin"];
    succeeds(home, &[&["import", from][..], &opened].concat());

    let (photo, kept, album) = {
        let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open");
        let photo = ws.asset_ids()[0];
        let kept = ws.create_metadata_blob_path(&photo).expect("its place");
        (photo.to_string(), kept, ws.asset(&photo).unwrap().album_id)
    };
    let edit = ["edit", "caption", "Low tide", "--asset", &photo];
    succeeds(home, &[&edit[..], &opened].concat());

    let nothing = serde_json::json!({
        "create_metadata": [],
        "album_documents": [],
        "stack_documents": [],
        "albums_without_document": [],
        "not_in_an_import_record": [],
        "unread": [],
    });
    assert_eq!(check(home, at), (Some(0), nothing.clone()));

    // As an import leaves it that is killed while it makes the album.
    let documents = library.join(".library/docs/albums");
    std::fs::remove_dir_all(&documents).unwrap();
    let (status, lost) = check(home, at);
    assert_eq!(status, Some(0), "the album works, and has its name");
    let without = serde_json::json!([album.to_string()]);
    assert_eq!(lost["albums_without_document"], without);
    succeeds(
        home,
        &[&["library", "check", "--repair"][..], &opened].concat(),
    );
    assert_eq!(check(home, at), (Some(0), nothing));

    std::fs::remove_dir_all(library.join(".library/imports")).unwrap();
    let (status, lost) = check(home, at);
    assert_eq!(status, Some(0), "it may have a harmless reason");
    let unnamed = lost["not_in_an_import_record"].as_array().expect("a list");
    assert_eq!(unnamed.len(), 3, "{lost}");

    std::fs::remove_file(kept).unwrap();
    let document = format!(".library/docs/albums/{}.cbor", album.simple());
    std::fs::remove_file(library.join(document)).unwrap();
    let (status, lost) = check(home, at);
    assert_eq!(status, Some(6), "{lost}");
    assert_eq!(lost["create_metadata"], serde_json::json!([photo]));
    assert_eq!(
        lost["album_documents"],
        serde_json::json!([album.to_string()])
    );
}
