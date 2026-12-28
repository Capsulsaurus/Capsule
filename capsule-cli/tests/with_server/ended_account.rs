//! Leaving an ended account with every photo, each step by the real binary. One owner has nothing but
//! the recovery secret, the other only a device the account listed. Somebody who copied a device
//! deleted a photo with no window before.

use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_core::crypto::account_revocation::RevocationCore;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::proxy::{Fault, Loss, Proxy};

use super::*;

/// Run `command` on the library at `root`, which succeeds, and give its document.
fn done(machine: &Machine, command: &[&str], root: &Path, stdin: &str) -> Value {
    let args = with_library(command, root);
    let out = machine.run(&args, stdin);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "capsule {args:?}: {said}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("capsule {args:?}: {said}"))
}

/// Every JPEG of the folder `at`, by its bytes. What the export says of them is left out.
fn photos(at: &Path) -> BTreeSet<Vec<u8>> {
    let mut found = BTreeSet::new();
    let mut folders = vec![at.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).expect("a file");
            if bytes.starts_with(&[0xff, 0xd8]) {
                found.insert(bytes);
            }
        }
    }
    found
}

/// An account that ended, and what its owner may have left.
struct Ended {
    scratch: TempDir,
    server: Server,
    email: String,
    account: uuid::Uuid,
    /// A device that joined before the end, and its library.
    listed: (Machine, PathBuf),
    secret: String,
    originals: BTreeSet<Vec<u8>>,
    /// The photo a thief deleted.
    deleted: String,
}

/// Two photos are pushed, a second device joins, the account ends, and then one photo is deleted from
/// a copy of the first device, with a window of no days.
async fn ended(name: &str) -> Ended {
    let server = Box::pin(Server::boot()).await;
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let owner = Box::pin(Device::register_at(server.base_url(), name, SHIPPED_KDF)).await;
    let first = Machine::new(&scratch, "first", &server);
    let second = Machine::new(&scratch, "second", &server);
    first.sign_in(&owner.email).await;
    second.sign_in(&owner.email).await;
    let Device {
        workspace,
        root,
        email,
        ..
    } = owner;
    let account = workspace.user_id();
    drop(workspace);
    off_the_runtime(move || {
        let secret = set_up_recovery(&first, root.path());
        let mut originals = BTreeSet::new();
        for seed in [1, 2] {
            let mut bytes = synthetic_jpeg();
            bytes.extend(std::iter::repeat_n(seed, 70_000));
            let photo = scratch.path().join(format!("{seed}.jpg"));
            std::fs::write(&photo, &bytes).expect("a photo");
            done(&first, &["import", text(&photo)], root.path(), PASS);
            originals.insert(bytes);
        }
        done(&first, &["push"], root.path(), PASS);
        let library = second.home.join("library");
        recover(&second, &library, &secret);
        done(&second, &["sync"], &library, PASS);

        let listed = done(&first, &["library", "list"], root.path(), PASS);
        let deleted = listed["assets"][1]["asset_id"].as_str().expect("an id");
        done(&first, &["auth", "end-account", "--yes"], root.path(), PASS);
        let delete = ["trash", "delete", "--retain-days", "0", "--asset", deleted];
        done(&first, &delete, root.path(), PASS);
        Ended {
            deleted: deleted.to_owned(),
            scratch,
            server,
            email,
            account,
            listed: (second, library),
            secret,
            originals,
        }
    })
    .await
}

fn recover(machine: &Machine, library: &Path, secret: &str) -> Value {
    let command = ["auth", "recover", "--recovery-secret-stdin"];
    done(machine, &command, library, &format!("{secret}\n{PASS}"))
}

/// Everything in the library at `root` is exported as it is.
fn export(machine: &Machine, root: &Path, out: &Path) -> BTreeSet<Vec<u8>> {
    let command = [
        "export",
        "run",
        "--preset",
        "archive",
        "--container",
        "folder",
        "--out",
        text(out),
    ];
    let exported = done(machine, &command, root, PASS);
    let found = photos(out);
    assert_eq!(found.len(), 2, "{exported}");
    found
}

/// The photos at `folder` are in a new account afterwards, each of them on its server.
async fn moves_in(ended: &Ended, folder: PathBuf) {
    let machine = Machine::new(&ended.scratch, "after", &ended.server);
    let originals = ended.originals.clone();
    off_the_runtime(move || {
        let root = machine.home.join("library");
        std::fs::create_dir_all(&machine.home).expect("a home");
        let made = machine.run(&["library", "init", text(&root), "--json"], "");
        assert!(made.status.success(), "{made:?}");
        let register = [
            "auth",
            "register",
            "--email",
            "after@example.com",
            "--password-stdin",
        ];
        done(&machine, &register, &root, &format!("{PASSWORD}\n{PASS}"));
        done(&machine, &["import", text(&folder)], &root, PASS);
        done(&machine, &["push"], &root, PASS);
        let verified = done(&machine, &["verify"], &root, PASS);
        assert_eq!(verified["durable_assets"], verified["assets"], "{verified}");
        // The metadata files beside the photos are read and are no assets.
        assert_eq!(verified["assets"], originals.len(), "{verified}");
        assert_eq!(photos(&root.join("media")), originals);
    })
    .await;
}

/// The recovery secret alone brings a new device to every photo, the deleted one included, although
/// the account takes no new device.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_recovery_secret_alone_takes_every_photo_out_of_an_ended_account() {
    let ended = Box::pin(ended("ended-secret")).await;
    let new = Machine::new(&ended.scratch, "new", &ended.server);
    new.sign_in(&ended.email).await;
    let folder = ended.scratch.path().join("taken");
    let (secret, out, deleted) = (ended.secret.clone(), folder.clone(), ended.deleted.clone());
    let taken = off_the_runtime(move || {
        let library = new.home.join("library");
        let recovered = recover(&new, &library, &secret);
        assert_eq!(recovered["account_ended"], true, "{recovered}");
        done(&new, &["sync"], &library, PASS);
        // The server takes no restore from a device the account does not list. The library has it.
        let restore = ["trash", "restore", "--asset", &deleted];
        let restored = new.run(&with_library(&restore, &library), PASS);
        let report: Value = serde_json::from_slice(&restored.stdout).expect("a report");
        assert_eq!(report["failed"], 1, "{report}");
        export(&new, &library, &out)
    })
    .await;
    assert_eq!(taken, ended.originals);
    moves_in(&ended, folder).await;
}

/// The server's word is not enough to keep a library that the account does not list. Where it says
/// that the account ended and has no certificate, or has one by a key that is not the account's, the
/// recovery fails and leaves nothing. The same recovery stands on the owner's own certificate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_the_owner_did_not_sign_keeps_no_recovered_library() {
    let ended = Box::pin(ended("ended-forged")).await;
    let mut new = Machine::new(&ended.scratch, "new", &ended.server);
    let proxy = Proxy::before(ended.server.base_url());
    new.endpoint = proxy.url();
    new.sign_in(&ended.email).await;
    let core = RevocationCore {
        user_id: ended.account,
        revoked_at: "2026-12-26T00:00:00Z".to_owned(),
    };
    let another = core.sign(&HybridSigningKey::from_seed64(&[7; 64]));
    let another = capsule_core::cbor::to_canonical_vec(&another).expect("it encodes");
    let another = serde_json::json!({ "certificate": BASE64.encode(another) }).to_string();
    let secret = ended.secret.clone();
    off_the_runtime(move || {
        let library = new.home.join("library");
        let command = ["auth", "recover", "--recovery-secret-stdin"];
        let args = with_library(&command, &library);
        let answers = format!("{secret}\n{PASS}");
        for loss in [Loss::Refused, Loss::Forged(another.leak())] {
            proxy.play(Some(Fault {
                method: "GET",
                starts: "/.well-known/capsule/account-revocations/",
                ends: "",
                loss,
            }));
            new.refuses(&args, &answers, "The owner ended this account");
            assert_eq!(proxy.struck(), 1, "{loss:?}");
            assert!(!library.exists(), "{loss:?}: a library is left");
        }
        proxy.play(None);
        let recovered = recover(&new, &library, &secret);
        assert_eq!(recovered["account_ended"], true, "{recovered}");
    })
    .await;
}

/// A device the account listed takes the deleted photo back out of the trash, and exports everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_device_alone_takes_every_photo_out_of_an_ended_account() {
    let ended = Box::pin(ended("ended-device")).await;
    let folder = ended.scratch.path().join("taken");
    let (other, library) = ended.listed.clone();
    // The end signed every other device out.
    other.sign_in(&ended.email).await;
    let (out, deleted) = (folder.clone(), ended.deleted.clone());
    let taken = off_the_runtime(move || {
        done(&other, &["sync"], &library, PASS);
        let restore = ["trash", "restore", "--asset", &deleted];
        let restored = done(&other, &restore, &library, PASS);
        assert_eq!(restored["applied"], 1, "{restored}");
        done(&other, &["sync"], &library, PASS);
        export(&other, &library, &out)
    })
    .await;
    assert_eq!(taken, ended.originals);
    moves_in(&ended, folder).await;
}
