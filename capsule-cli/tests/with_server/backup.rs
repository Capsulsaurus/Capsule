//! `capsule backup`: a library is written to a file, checked, and restored on a new machine, each
//! by the real binary and without a terminal.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use capsule_e2e::fixtures::synthetic_jpeg;
use serde_json::json;

use super::*;

const CHECKED: [&str; 10] = [
    "path",
    "committed",
    "assets",
    "added",
    "without_metadata",
    "held",
    "differing",
    "photos",
    "refused",
    "revoked_exporter",
];

/// Every custody-receipt log of the library at `root`, by its file name, which names the asset.
fn receipt_logs(root: &Path) -> BTreeMap<OsString, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.join("media")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if path.to_string_lossy().ends_with(".receipts.cbor") {
                let bytes = std::fs::read(&path).expect("a log");
                found.insert(path.file_name().expect("a name").to_owned(), bytes);
            }
        }
    }
    found
}

/// Only the recovery secret in force writes a backup, a missing original is named and stops it, and
/// the file restores the library, its custody receipts included, on a machine that has nothing but
/// the account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_is_written_checked_and_restored() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "json-backup",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    let new = Machine::new(&scratch, "new", &server);
    machine.sign_in(&owner.email).await;
    new.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    off_the_runtime(move || {
        let root = root.path();
        let photo = scratch.path().join("beach.jpg");
        std::fs::write(&photo, synthetic_jpeg()).expect("a photo");
        let out = machine.run(&with_library(&["import", text(&photo)], root), PASS);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let photo_id = {
            let list = with_library(&["library", "list"], root);
            let out = machine.run(&list, PASS);
            let listed: Value = serde_json::from_slice(&out.stdout).expect("the photos");
            listed["assets"][0]["asset_id"]
                .as_str()
                .expect("an id")
                .to_owned()
        };
        let edit = |change: &[&'static str]| {
            let words = [&["edit"], change, &["--asset", &photo_id]].concat();
            let out = machine.run(&with_library(&words, root), PASS);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        edit(&["caption", "Low tide"]);

        let folder = scratch.path().join("backups");
        std::fs::create_dir(&folder).expect("a folder");
        let file = folder.join("backup.tar");
        let command = |action: &'static str, root| {
            with_library(
                &["backup", action, text(&file), "--recovery-secret-stdin"],
                root,
            )
        };
        let export = command("export", root);
        machine.refuses(&export, &format!("{PASS}a\n"), "recovery is not set up");
        let secret = set_up_recovery(&machine, root);
        let out = machine.run(&with_library(&["push"], root), PASS);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let typed = format!("{PASS}{secret}\n");
        machine.refuses(
            &export,
            &format!("{PASS}hunter2\n"),
            "not the recovery secret in force",
        );
        let left = || std::fs::read_dir(&folder).expect("the folder").count();
        assert_eq!(left(), 0, "a refused export wrote something");

        let fields = ["path", "bytes", "assets", "checked_with_server"];
        let exported = machine.document(&export, &typed, &fields);
        assert_eq!(exported["assets"], 1, "{exported}");
        assert_eq!(exported["checked_with_server"], true, "{exported}");
        assert_eq!(left(), 1, "a temporary file stayed");

        let verified = machine.document(&command("verify", root), &typed, &CHECKED);
        assert_eq!(
            (&verified["assets"], &verified["held"]),
            (&1.into(), &1.into())
        );
        let out = machine.run(&command("verify", root), &format!("{PASS}hunter2\n"));
        assert_eq!(out.status.code(), Some(6));

        let library = scratch.path().join("recovered");
        let recover = [
            "auth",
            "recover",
            "--library",
            text(&library),
            "--recovery-secret-stdin",
            "--passphrase-stdin",
            "--json",
        ];
        let out = new.run(&recover, &format!("{secret}\n{PASS}"));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let restore = command("restore", &library);
        for _ in 0..2 {
            let planned = new.document(&restore, &typed, &CHECKED);
            assert_eq!(planned["committed"], false, "{planned}");
            assert_eq!(planned["added"], 1, "a dry run restored something");
            assert_eq!(
                planned["photos"],
                json!([{"asset_id": photo_id, "outcome": "added", "reason": null}])
            );
        }
        let commit = [&restore[..], &["--commit"]].concat();
        let restored = new.document(&commit, &typed, &CHECKED);
        assert_eq!(restored["added"], 1, "{restored}");
        assert_eq!(restored["without_metadata"], 0, "{restored}");
        assert_eq!(new.document(&commit, &typed, &CHECKED)["held"], 1);
        // Taken in March 2019, as its EXIF says, and captioned.
        let filed = library.join("media/2019/2019-03");
        assert!(filed.is_dir(), "it is filed under the day it was taken");
        let show = with_library(&["show", &photo_id], &library);
        let shown = new.run(&show, PASS);
        let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
        assert!(shown.contains("Low tide"), "{shown}");
        // The custody receipts of the push are evidence, and come back byte for byte.
        let receipts = receipt_logs(root);
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipt_logs(&library), receipts);

        // A photo changed since stays as it is, and both forms of the report say why.
        edit(&["caption", "High tide"]);
        let kept = machine.document(&command("restore", root), &typed, &CHECKED);
        assert_eq!(kept["photos"][0]["outcome"], "older", "{kept}");
        assert_eq!(kept["differing"], 1, "{kept}");
        let spoken: Vec<_> = command("restore", root)
            .into_iter()
            .filter(|word| *word != "--json")
            .collect();
        let out = machine.run(&spoken, &typed);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            said.contains(&photo_id) && said.contains("later version"),
            "{said}"
        );

        // A file that lost a byte is refused, whatever it holds.
        let whole = std::fs::read(&file).expect("the backup");
        let mut damaged = whole.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        std::fs::write(&file, &damaged).expect("damage it");
        let out = machine.run(&command("verify", root), &typed);
        assert_eq!(
            out.status.code(),
            Some(6),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::write(&file, &whole).expect("mend it");

        // An export that cannot hold every photo names them and leaves the last backup alone.
        let original =
            capsule_library::lifecycle::Workspace::open(root, PASS.trim().as_bytes(), SHIPPED_KDF)
                .map(|ws| {
                    let id = ws.asset_ids()[0];
                    (id, ws.original_path(&id).expect("its original"))
                })
                .expect("the library opens");
        std::fs::remove_file(&original.1).expect("the original goes");
        machine.refuses(&export, &typed, &original.0.to_string());
        assert_eq!(std::fs::read(&file).expect("the backup"), whole);
    })
    .await;
}

/// A photo whose metadata in the file does not stand is restored without it. Both forms of the
/// report count and name it, a check or a dry run exits 6, and the restore exits 8.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_restored_without_its_metadata_is_named_and_is_a_failure() {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(
        server.base_url(),
        "bare-backup",
        SHIPPED_KDF,
    ))
    .await;
    let machine = Machine::new(&scratch, "home", &server);
    let new = Machine::new(&scratch, "new", &server);
    machine.sign_in(&owner.email).await;
    new.sign_in(&owner.email).await;
    let Device {
        workspace, root, ..
    } = owner;
    drop(workspace);

    off_the_runtime(move || {
        let root = root.path();
        let photo = scratch.path().join("beach.jpg");
        std::fs::write(&photo, synthetic_jpeg()).expect("a photo");
        let out = machine.run(&with_library(&["import", text(&photo)], root), PASS);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let secret = set_up_recovery(&machine, root);
        let typed = format!("{PASS}{secret}\n");

        // The library's copy of the sealed metadata loses a bit, and the backup carries it so.
        let sealed = sealed_metadata_under(&root.join("media")).expect("the sealed metadata");
        let mut bytes = std::fs::read(&sealed).expect("the sealed metadata");
        *bytes.last_mut().expect("some bytes") ^= 1;
        std::fs::write(&sealed, bytes).expect("damage it");
        let file = scratch.path().join("backup.tar");
        let command = |action: &'static str, root| {
            with_library(
                &["backup", action, text(&file), "--recovery-secret-stdin"],
                root,
            )
        };
        let fields = ["path", "bytes", "assets", "checked_with_server"];
        machine.document(&command("export", root), &typed, &fields);

        let library = scratch.path().join("recovered");
        let recover = [
            "auth",
            "recover",
            "--library",
            text(&library),
            "--recovery-secret-stdin",
            "--passphrase-stdin",
            "--json",
        ];
        let out = new.run(&recover, &format!("{secret}\n{PASS}"));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let verify = command("verify", &library);
        let restore = command("restore", &library);
        let commit = [&restore[..], &["--commit"]].concat();
        let would = "1 photo(s) of the backup have no metadata that can be restored.";
        let did = "1 photo(s) of the backup were restored without their metadata.";
        // The plain form of the two that change nothing comes before the restore.
        for words in [&verify, &restore] {
            let spoken: Vec<_> = words
                .iter()
                .copied()
                .filter(|word| *word != "--json")
                .collect();
            let out = new.run(&spoken, &typed);
            let (said, erred) = (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            );
            assert_eq!(out.status.code(), Some(6), "{said}{erred}");
            let line = said
                .lines()
                .find(|line| line.contains("without its metadata: "))
                .unwrap_or_else(|| panic!("no line names it: {said}"));
            assert!(line.contains("not the one its chain commits to"), "{line}");
            assert!(erred.contains(would), "{erred}");
            assert!(!said.contains("The file is whole"), "{said}");
        }
        for (words, committed, exit, kind, summary) in [
            (&verify, false, 6, "integrity", would),
            (&restore, false, 6, "integrity", would),
            (&commit, true, 8, "partial", did),
        ] {
            let out = new.run(words, &typed);
            let erred = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(out.status.code(), Some(exit), "{erred}");
            let report: Value = serde_json::from_slice(&out.stdout).expect("one document");
            assert_fields(&report, &CHECKED);
            assert_eq!(report["committed"], committed, "{report}");
            assert_eq!(report["added"], 1, "{report}");
            assert_eq!(report["without_metadata"], 1, "{report}");
            assert_eq!(report["refused"], json!([]), "{report}");
            let photo = &report["photos"][0];
            assert_eq!(photo["outcome"], "added_without_metadata", "{report}");
            let reason = photo["reason"].as_str().expect("a reason");
            assert!(reason.contains("not the one its chain commits to"));
            let failure: Value =
                serde_json::from_str(erred.lines().last().expect("a line")).expect("JSON");
            assert_eq!(failure["error"]["kind"], kind, "{failure}");
            assert_eq!(failure["error"]["message"], summary, "{failure}");
        }
        assert_eq!(new.document(&restore, &typed, &CHECKED)["held"], 1);
    })
    .await;
}

/// The sealed metadata of the one asset below `folder`.
fn sealed_metadata_under(folder: &Path) -> Option<PathBuf> {
    std::fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find_map(|path| {
            if path.is_dir() {
                return sealed_metadata_under(&path);
            }
            path.to_string_lossy()
                .ends_with(".metadata.bin")
                .then_some(path)
        })
}
