//! Case 21: the account's recovery backup outlives the server's copy of it (#1710).
//!
//! The commands' own flows run against the booted server: an escrow set up, copied by a sync,
//! written to a kit, and recovered from the kit with the server switched off.
#![cfg(test)]

use capsule_cli::remote::recovery_kit::{self, KitStanding, SecretCheck};
use capsule_cli::remote::{self, RemoteConfig, RemoteError, Replace};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::primitives::{Argon2Params, DeviceTier};
use capsule_e2e::{Device, Server};

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

#[tokio::test]
async fn e2e_case_21_a_kit_brings_the_account_back_without_a_server() {
    let server = Server::boot().await;
    let mut owner = Device::register(&server, "recovery-kit").await;
    owner.import_jpeg("home.jpg");
    let trip = owner.workspace.create_album("Trip").expect("an album");
    let home = tempfile::tempdir().expect("the CLI home");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let store = SessionStore::new(home.path().join("session.json"));
    let session = owner.session.export().await.expect("a live session");
    store.save(&session).expect("the session persists");

    let out = home.path().join("kit");
    let none = recovery_kit::write_kit(&remote, &store, &owner.workspace, &out).await;
    assert!(matches!(none, Err(RemoteError::NoRecoveryCopy)), "{none:?}");

    let mut secret = String::new();
    remote::auth_escrow(
        &remote,
        &store,
        &mut owner.workspace,
        Replace::No,
        DeviceTier::LowRam,
        |minted| {
            secret = minted.to_hex();
            true
        },
    )
    .await
    .expect("recovery is set up");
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

    let nothing = recovery_kit::restore(&remote, &store, &owner.workspace)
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
