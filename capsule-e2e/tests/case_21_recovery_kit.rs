//! **E2E case 21**: the account's recovery backup outlives the server's copy of it (#1710).
//!
//! The commands' own flows run against the booted server: an escrow set up, copied by a sync,
//! written to a kit, and recovered from the kit with the server switched off.
#![cfg(test)]

use std::path::Path;

use capsule_cli::remote::recovery_kit::{self, KitStanding, SecretCheck};
use capsule_cli::remote::{self, RecoveryChange, RemoteConfig, RemoteError, Replace};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::primitives::{Argon2Params, DeviceTier};
use capsule_e2e::{Device, FAST_KDF, PASSPHRASE, PASSWORD, Server};
use capsule_library::lifecycle::Workspace;

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn config(server: &Server) -> RemoteConfig {
    RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    }
}

/// Set recovery up, or replace it, and return the new secret.
async fn escrow(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &mut Workspace,
    replace: Replace<'_>,
) -> String {
    let mut secret = String::new();
    remote::auth_escrow(
        remote,
        store,
        library,
        replace,
        DeviceTier::LowRam,
        |minted| {
            secret = minted.to_hex();
            true
        },
    )
    .await
    .expect("recovery is set up");
    secret
}

/// The folder of a library as it is now, without the lock of whoever has it open.
fn copy_of(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a folder");
    for entry in std::fs::read_dir(from).expect("the library's folder") {
        let entry = entry.expect("an entry");
        if entry.file_name() == "lock" {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type().expect("its type").is_dir() {
            copy_of(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("a copy");
        }
    }
}

#[tokio::test]
async fn e2e_case_21_a_kit_brings_the_account_back_without_a_server() {
    let server = Server::boot().await;
    let mut owner = Device::register(&server, "recovery-kit").await;
    owner.import_jpeg("home.jpg");
    let trip = owner.workspace.create_album("Trip").expect("an album");
    let home = tempfile::tempdir().expect("the CLI home");
    let remote = config(&server);
    let store = SessionStore::new(home.path().join("session.json"));
    let session = owner.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");

    let out = home.path().join("kit");
    let none = recovery_kit::write_kit(&remote, &store, &owner.workspace, &out).await;
    assert!(matches!(none, Err(RemoteError::NoRecoveryCopy)), "{none:?}");

    let secret = escrow(&remote, &store, &mut owner.workspace, Replace::No).await;
    let report = remote::auth_recovery(&remote, &store, Some(&mut owner.workspace))
        .await
        .expect("the standing");
    let checks = report.checks.expect("a library was given");
    assert_eq!(checks.secret, SecretCheck::Scheduled);
    assert_eq!(checks.kit, KitStanding::None);

    let kit = recovery_kit::write_kit(&remote, &store, &owner.workspace, &out)
        .await
        .expect("a kit");
    assert!(kit.up_to_date);
    assert_eq!(kit.albums, 2, "the default album and the trip");
    let again = recovery_kit::write_kit(&remote, &store, &owner.workspace, &out).await;
    assert!(again.is_err(), "a kit is never written over a file");

    let checked = recovery_kit::check(&remote, &store, &owner.workspace, &secret)
        .await
        .expect("the secret works");
    assert_eq!(checked.kit, KitStanding::Current);
    let wrong = recovery_kit::check(&remote, &store, &owner.workspace, "wrong").await;
    assert!(matches!(wrong, Err(RemoteError::WrongRecoverySecret)));

    let nothing = recovery_kit::restore(&remote, &store, &mut owner.workspace)
        .await
        .expect("nothing is lost");
    assert!(!nothing.backup && nothing.albums == 0);

    // The server is gone. The file has the albums, and the paper the account.
    drop(server);
    let file = std::fs::read(&out).expect("the kit");
    for (name, bytes, albums) in [
        ("file", file, true),
        ("paper", kit.printed.into_bytes(), false),
    ] {
        let target = home.path().join(name);
        let (recovered, _) = recovery_kit::recover_from_kit(&bytes, &target, &secret, b"new", FAST)
            .expect("the account is recovered");
        assert_eq!(recovered.user_id(), owner.workspace.user_id());
        assert_eq!(recovered.user_ik_public(), owner.workspace.user_ik_public());
        assert_eq!(recovered.album_key_escrow(&trip).is_ok(), albums);
    }
    let refused = home.path().join("refused");
    let bytes = std::fs::read(&out).expect("the kit");
    let wrong = recovery_kit::recover_from_kit(&bytes, &refused, "wrong", b"new", FAST);
    assert!(matches!(wrong, Err(RemoteError::WrongRecoverySecret)));
    assert!(!refused.exists());
}

/// The server lost the account and everything in it, at an escrow that had been replaced. The
/// owner registers again from a library with photos, and gives back the directory, the escrow at its
/// generation and every album. The secret then opens the account on a new machine.
#[tokio::test]
async fn e2e_case_21_a_device_gives_a_lost_account_back() {
    let server = Box::pin(Server::boot()).await;
    let mut owner = Box::pin(Device::register(&server, "lost-account")).await;
    owner.import_jpeg("home.jpg");
    let trip = owner.workspace.create_album("Trip").expect("an album");
    let home = tempfile::tempdir().expect("the CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let session = owner.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");
    let remote = config(&server);
    let library = &mut owner.workspace;
    let first = Box::pin(escrow(&remote, &store, library, Replace::No)).await;
    let again = Replace::AtOnce { current: &first };
    let secret = Box::pin(escrow(&remote, &store, library, again)).await;
    // It never synced since: the copy is made with the store.
    drop(server);

    let server = Box::pin(Server::boot()).await;
    let remote = config(&server);
    let registered = remote::auth_register(&remote, &store, library, &owner.email, PASSWORD)
        .await
        .expect("the address is free again");
    assert_eq!(
        registered.directory_version, None,
        "the library keeps its id"
    );
    // A new secret is refused before it is shown: the server could not tell it from an old escrow.
    let new_secret = Box::pin(remote::auth_escrow(
        &remote,
        &store,
        library,
        Replace::No,
        DeviceTier::LowRam,
        |_| panic!("a secret nothing will hold"),
    ))
    .await;
    assert!(
        matches!(new_secret, Err(RemoteError::RecoveryBackupLost)),
        "{new_secret:?}"
    );
    let restored = Box::pin(recovery_kit::restore(&remote, &store, library))
        .await
        .expect("the server takes it back");
    assert!(restored.backup);
    assert_eq!(restored.albums, 2, "the default album and the trip");
    let report = remote::auth_recovery(&remote, &store, Some(library))
        .await
        .expect("the standing");
    assert_eq!(report.change, None, "{report:?}");
    assert_eq!(report.backup.expect("a backup").generation, 2);
    let nothing = Box::pin(recovery_kit::restore(&remote, &store, library))
        .await
        .expect("nothing is lost");
    assert!(!nothing.backup && nothing.albums == 0);

    let target = home.path().join("recovered");
    let recovered = Box::pin(remote::auth_recover(
        &remote, &store, &target, &secret, b"new", FAST,
    ))
    .await
    .expect("the account is recovered")
    .workspace;
    assert_eq!(recovered.user_id(), library.user_id());
    assert_eq!(recovered.user_ik_public(), library.user_ik_public());
    assert!(recovered.album_key_escrow(&trip).is_ok());
}

/// A server serves the escrow from before the recovery key was replaced to a device that never saw
/// a later one. The identity key signed it, and still its key does not return to the directory. The
/// device fetches it once and not at every sync, because the fetches are few.
#[tokio::test]
async fn e2e_case_21_a_replaced_backup_does_not_come_back() {
    let server = Box::pin(Server::boot()).await;
    let mut owner = Box::pin(Device::register(&server, "old-backup")).await;
    owner.import_jpeg("home.jpg");
    let home = tempfile::tempdir().expect("the CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let session = owner.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");
    let remote = config(&server);
    let library = &mut owner.workspace;
    let first = Box::pin(escrow(&remote, &store, library, Replace::No)).await;
    recovery_kit::write_kit(&remote, &store, library, &home.path().join("kit"))
        .await
        .expect("a kit, and with it the copy");
    let before = home.path().join("before");
    copy_of(owner.root.path(), &before);
    let again = Replace::AtOnce { current: &first };
    Box::pin(escrow(&remote, &store, library, again)).await;
    drop(server);

    // The hostile server: it has the account as it was before.
    let server = Box::pin(Server::boot()).await;
    let remote = config(&server);
    let mut old = Workspace::open(&before, PASSPHRASE, FAST_KDF).expect("the earlier library");
    remote::auth_register(&remote, &store, &mut old, &owner.email, PASSWORD)
        .await
        .expect("an account");
    Box::pin(recovery_kit::restore(&remote, &store, &mut old))
        .await
        .expect("the first backup is in force there");

    let newer = home.path().join("newer");
    copy_of(owner.root.path(), &newer);
    for memory in ["escrow.cbor", "recovery-copy.cbor"] {
        std::fs::remove_file(newer.join(".library").join(memory)).expect("it had one");
    }
    let mut joined = Workspace::open(&newer, PASSPHRASE, FAST_KDF).expect("the joined device");
    let named = joined.device_directory().clone();
    let fetched = || async {
        remote::auth_activity(&remote, &store, None)
            .await
            .expect("the log")
            .iter()
            .filter(|event| event.kind == "escrow.fetched")
            .count()
    };
    let before = fetched().await;
    for _ in 0..3 {
        let report = Box::pin(remote::auth_recovery(&remote, &store, Some(&mut joined)))
            .await
            .expect("the standing");
        assert_eq!(report.change, Some(RecoveryChange::RolledBack));
        assert_eq!(joined.device_directory(), &named);
        assert_eq!(fetched().await, before + 1);
    }
}
