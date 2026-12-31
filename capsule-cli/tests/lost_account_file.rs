//! A library that lost a file with its keys, `.library/account.cbor` or `.library/albums.cbor`,
//! through the real `capsule` binary: each command that would open it refuses, says which file to
//! put back, and changes nothing.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::Workspace;

const PASSPHRASE: &str = "lost-account-file-passphrase";

/// A token cost for the account the fixture seeds. The binary runs the cost the file records.
const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A temp directory that removes itself.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-scratch-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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
    // A command that refuses before it reads the passphrase may have closed the pipe.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let _ = stdin.write_all(format!("{PASSPHRASE}\n").as_bytes());
    drop(stdin);
    child.wait_with_output().expect("wait for capsule")
}

/// Every file under `root`, with what it holds.
fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("read a folder of the library") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = std::fs::read(&path).expect("read a file of the library");
                found.insert(path, bytes);
            }
        }
    }
    found
}

#[test]
fn a_library_that_lost_its_account_file_opens_again_once_it_is_back() {
    refused_until_it_is_back("account.cbor");
}

#[test]
fn a_library_that_lost_its_album_keys_opens_again_once_they_are_back() {
    refused_until_it_is_back("albums.cbor");
}

fn refused_until_it_is_back(lost: &str) {
    let scratch = ScratchDir::new();
    let home = scratch.0.as_path();
    let library = home.join("library");
    let photos = home.join("photos");
    std::fs::create_dir(&photos).expect("create the source folder");
    std::fs::write(photos.join("photo.jpg"), b"\xFF\xD8\xFF\xD9").expect("write a photo");
    let mut ws = Workspace::create_with_params(&library, PASSPHRASE.as_bytes(), FAST_KDF)
        .expect("create the library");
    ws.create_album("Trip").expect("create an album");
    drop(ws);

    let file = library.join(".library").join(lost);
    let kept = home.join(lost);
    std::fs::rename(&file, &kept).expect("take the file away");
    let before = contents(&library);

    let at = library.to_str().expect("scratch paths are UTF-8");
    let source = photos.to_str().expect("scratch paths are UTF-8");
    let list = ["library", "list", "--library", at, "--passphrase-stdin"];
    let import = ["import", source, "--library", at, "--passphrase-stdin"];
    let dry_run = [&import[..], &["--dry-run"]].concat();
    let doctor = ["doctor", "--library", at, "--passphrase-stdin"];
    for args in [&list[..], &import, &dry_run, &doctor] {
        let out = capsule(home, args);
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(!out.status.success(), "{args:?} succeeded:\n{said}");
        assert!(
            said.contains(&format!(".library/{lost}")),
            "{args:?}:\n{said}"
        );
        assert!(said.contains("from a backup"), "{args:?}:\n{said}");
        assert!(contents(&library) == before, "{args:?} changed the library");
    }

    std::fs::rename(&kept, &file).expect("put the file back");
    let out = capsule(home, &list);
    assert!(out.status.success(), "{out:?}");
    let ws = Workspace::open(&library, PASSPHRASE.as_bytes(), FAST_KDF).expect("open the library");
    assert!(ws.albums().iter().any(|(_, name)| name == "Trip"));
}
