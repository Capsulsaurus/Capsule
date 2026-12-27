//! **E2E case 6** — backup → restore on a fresh device.
//!
//! Export a full backup → bootstrap a new device via passphrase and escrow → import the backup
//! → assert every asset present and verifiable.
//!
//! One test, the whole flow:
//!
//! - A escrows its master key at the low-RAM tier through the SDK's `RecoveryClient` over the
//!   real route; a second session fetches it byte for byte and `recover_master_key` yields A's
//!   key. Two Argon2id passes at `DeviceTier::LowRam` (the wrap and the recovery), which is the
//!   only memory-hard cost this crate pays: the tier is the thing under test here, so it is
//!   spelled out rather than made cheap.
//! - The new device opens *as A's account* with `Workspace::create_from_master`: the recovered
//!   master key, the server's account id, and A's sealed identity key. A stores the sealed
//!   identity in the escrow (#544, #1444) and the new session fetches it back, so every leg of the bootstrap crosses the wire: nothing but the recovery
//!   secret and the account's credentials is carried from A to the new device.
//! - The new device joins the account's device directory (#550): its own version-1 directory is
//!   refused as stale against the one A already published, so it fetches A's through the SDK's
//!   `DirectoryClient`, verifies it under the identity key it opened, appends itself with
//!   `Workspace::extend_account_directory` and publishes at the stored version + 1, keeping
//!   every device A listed.
//! - The new device imports A's backup under the exporter's verifying key, reads the asset byte
//!   for byte and walks its chain. The artifact carries the album's public authority (#468) and
//!   the adopted directory lists A's device, so `verify` accepts. The recovered album stays
//!   read-only. The export names [`FAST_KDF`] explicitly, and the import needs no such argument:
//!   the artifact records the cost it was wrapped under.
//!
//! A recovered device restores the account's originals over the wire as well (#741): every
//! album's keys ride the escrow, so `capsule auth recover` then `capsule restore` brings back every
//! original byte for byte, resuming an interrupted run from its part file.
//!
//! The crash half of the restore leg — `capsule restore` or its server `SIGKILL`ed mid-fetch, then
//! rerun until the originals on disk are the imported files byte for byte — is
//! `tests/kill_anywhere.rs`.

use std::collections::{BTreeMap, BTreeSet};

use capsule_cli::db::LocalDb;
use capsule_cli::remote::{self, AssetPushStatus, PushOptions, RemoteConfig, RemoteError, Replace};
use capsule_cli::restore::{
    AssetRestoreStatus, RESTORE_RANGE_WINDOW, RestoreOptions, RestoreScope, STAGING_DIR,
};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::encryption::{
    CIPHERTEXT_CHUNK, HEADER_LEN, PLAINTEXT_CHUNK, ciphertext_len,
};
use capsule_core::crypto::keys::{Account, MasterKey};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_core::crypto::provenance::ProvenanceChain;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::{Device, FAST_KDF, PASSPHRASE, PASSWORD, PROTOCOL_VERSION, Server};
use capsule_library::lifecycle::{FeedRecords, LifecycleError, Workspace, fetch_staging_name};
use capsule_sdk::auth::{AuthClient, Session};
use capsule_sdk::client::AuthenticatedClient;
use capsule_sdk::directory::{DirectoryClient, DirectoryError};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::recovery::{MintedSecret, RecoveryClient, RecoveryError};
use uuid::Uuid;

const RECOVERY_SECRET: &[u8] = b"seven words the user wrote down somewhere safe";
const BACKUP_PASSPHRASE: &[u8] = b"backup passphrase";

/// **E2E case 6**: the master key round-trips through the real escrow route, a new device opens
/// as A's account from it, and that device restores A's backup.
#[tokio::test]
async fn e2e_case_6_a_new_device_bootstraps_from_the_escrow_and_restores_the_backup() {
    let server = Server::boot().await;
    let mut a = Device::register(&server, "device-a").await;
    let asset = a.import_jpeg("keepsake.jpg");
    let archive = a.staging.path().join("backup.tar");
    a.workspace
        .export_backup_with_params(&archive, BACKUP_PASSPHRASE, FAST_KDF)
        .expect("the backup exports");

    let escrow = a
        .workspace
        .sign_root_escrow(RECOVERY_SECRET, DeviceTier::LowRam.params(), 1, None)
        .expect("the master key wraps under the recovery secret");
    let recovery_a =
        RecoveryClient::new(a.session.clone(), server.base_url()).expect("the API root parses");
    recovery_a
        .store_escrow(&escrow)
        .await
        .expect("the escrow stores");

    // The fresh device: a new session on the account, nothing else.
    let session_b = a.login_again(&server).await;
    let recovery_b =
        RecoveryClient::new(session_b.clone(), server.base_url()).expect("the API root parses");
    let fetched = recovery_b.fetch_escrow().await.expect("the escrow fetches");
    let wire = fetched.blob().clone();
    assert_eq!(
        fetched.escrow(),
        &escrow,
        "the escrow is ciphertext served verbatim"
    );
    let sealed_wire = fetched
        .sealed_identity()
        .expect("the escrow holds the sealed identity");

    let master = capsule_core::backup::recover_master_key(&wire, RECOVERY_SECRET)
        .expect("the recovery secret opens the escrow");

    // The new device opens as A's account: the recovered master key, the server's id for the
    // account, and A's identity key sealed under that master key — every input but the recovery
    // secret came over the wire.
    let root_b = tempfile::tempdir().expect("a fresh library root");
    let mut b = Workspace::create_from_master(
        root_b.path(),
        PASSPHRASE,
        FAST_KDF,
        MasterKey::from_bytes(*master),
        a.user_id,
        sealed_wire,
    )
    .expect("the recovered master key opens A's sealed identity");
    assert_eq!(b.user_id(), a.user_id, "B is A's account");
    assert_eq!(
        b.default_album_id(),
        a.workspace.default_album_id(),
        "the recovered master key is A's: it derives A's default album id"
    );
    assert_eq!(
        b.user_ik_public(),
        a.workspace.user_ik_public(),
        "B signs under the identity the server pinned for A"
    );
    assert_ne!(b.device_id(), a.workspace.device_id(), "B is a new device");
    assert!(b.asset_ids().is_empty(), "no prior state");

    // #550: B joins the account's published directory rather than replacing it. The directory
    // B was created with names only B at version 1, and the server already holds A's at a
    // higher version, so publishing it as-is is refused as stale.
    let directory_b = DirectoryClient::new(session_b, &server.auth_base());
    let stored = directory_b
        .fetch(a.user_id, &b.user_ik_public())
        .await
        .expect(
            "A's directory fetches and verifies under the IK B opened from the sealed identity",
        );
    assert!(stored.core.directory_version >= 1);
    assert_eq!(
        stored,
        a.directory(),
        "the server serves A's document verbatim"
    );
    assert_eq!(b.device_directory().core.directory_version, 1);
    assert!(matches!(
        directory_b
            .publish(b.device_directory(), &b.user_ik_public())
            .await,
        Err(DirectoryError::VersionConflict)
    ));

    let extended = b
        .extend_account_directory(&stored)
        .expect("B appends itself to the account's directory")
        .expect("the stored directory does not list B yet");
    assert_eq!(
        directory_b
            .publish(&extended, &b.user_ik_public())
            .await
            .expect("the extended directory publishes"),
        stored.core.directory_version + 1,
        "B publishes at stored + 1"
    );
    let republished = directory_b
        .fetch(a.user_id, &b.user_ik_public())
        .await
        .expect("the account's directory fetches again");
    assert_eq!(republished, extended);
    for device in &stored.core.devices {
        assert_eq!(
            republished.device(&device.device_id),
            Some(device),
            "every device the account already had survives B's publish"
        );
    }
    assert!(
        republished.device(&b.device_id()).is_some(),
        "and B is listed"
    );
    assert_eq!(
        republished.core.devices.len(),
        stored.core.devices.len() + 1
    );

    let restored = b
        .import_backup(&archive, BACKUP_PASSPHRASE)
        .expect("the backup imports under the exporter's key");
    assert_eq!(restored.added, 1);
    assert!(restored.refused.is_empty(), "{:?}", restored.refused);
    assert_eq!(b.asset_ids(), vec![asset]);
    assert_eq!(
        b.read_plaintext(&asset).expect("the asset decrypts"),
        synthetic_jpeg()
    );
    assert!(
        b.has_album(&a.workspace.default_album_id()),
        "the restore folded A's album keys into the new device"
    );

    // The restored chain is structurally intact, and the plaintext above is the manifest's:
    // the ciphertext decrypted under the recovered album key to the bytes A imported.
    let chain = &b.asset(&asset).expect("the restored asset").chain;
    assert_eq!(chain.records().len(), 1);
    ProvenanceChain::verify_walk(chain.records()).expect("the restored chain walks");

    // The artifact carries the album's public authority (the admin-signed epoch ledger a
    // manifest's write signature is checked against, #468), and B's directory is now the
    // account's, listing A's device (#550), so the restored asset verifies end to end.
    assert_eq!(
        b.verify(&asset)
            .expect("the restored album has an authority to verify under"),
        VerifyOutcome::Accept,
        "the restored asset verifies under the account directory B adopted"
    );

    // The restore escrowed no signing capability: the recovered album stays read-only.
    let other = a.staging.path().join("other.jpg");
    std::fs::write(&other, synthetic_jpeg()).expect("a second photo stages");
    assert!(matches!(
        b.import_asset(a.workspace.default_album_id(), &other),
        Err(LifecycleError::AlbumReadOnly(_))
    ));
}

/// **`capsule auth recover`**, the CLI's leg of case 6 (#544): the orchestration the command
/// runs — profile, escrow fetch, `recover_master_key`,
/// `create_from_master`, then joining the account's device directory (#625) — over the CLI's
/// own session store, against the real server.
///
/// The secret is a minted one, typed back as the hex the user was shown: the escrow is wrapped
/// under its bytes, which is the reading the command must try. Every refusal is driven before
/// the success and leaves nothing behind.
#[tokio::test]
async fn e2e_case_6_the_cli_recover_command_opens_a_new_library_as_the_account() {
    let server = Server::boot().await;
    let a = Device::register(&server, "cli-recover").await;
    let secret = MintedSecret::generate();
    let escrow = a
        .workspace
        .sign_root_escrow(secret.as_bytes(), DeviceTier::LowRam.params(), 1, None)
        .expect("the master key wraps under the minted secret");

    // The CLI's state: the session `capsule auth login` persists on the new machine.
    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let library = home.path().join("recovered");

    // No session stored: nothing to recover as.
    assert!(matches!(
        remote::auth_recover(
            &remote,
            &store,
            &library,
            &secret.to_hex(),
            PASSPHRASE,
            FAST_KDF
        )
        .await,
        Err(RemoteError::NotAuthenticated)
    ));

    let signed_in = a.login_again(&server).await;
    store
        .save(&signed_in.export().await.expect("a live session exports"))
        .expect("the session persists");

    // An account with no escrow says so before any key derivation.
    let recovery_a =
        RecoveryClient::new(a.session.clone(), server.base_url()).expect("the API root parses");
    let Err(missing) = remote::auth_recover(
        &remote,
        &store,
        &library,
        &secret.to_hex(),
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    else {
        panic!("no escrow is stored yet, so recovery cannot succeed");
    };
    assert!(
        matches!(missing, RemoteError::Recovery(RecoveryError::NotEnrolled)),
        "got {missing:?}"
    );
    assert_eq!(missing.error_code(), Some("error.escrow.not_stored"));
    assert!(!library.exists(), "a refused recovery writes nothing");

    recovery_a
        .store_escrow(&escrow)
        .await
        .expect("the escrow stores");

    // The wrong secret opens nothing, and writes nothing.
    let Err(wrong) = remote::auth_recover(
        &remote,
        &store,
        &library,
        &MintedSecret::generate().to_hex(),
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    else {
        panic!("another secret does not open the escrow");
    };
    assert!(
        matches!(wrong, RemoteError::WrongRecoverySecret),
        "got {wrong:?}"
    );
    assert!(!library.exists(), "a refused recovery writes nothing");

    // The secret as the user was shown it: a new library, as A's account, on a new device.
    let recovered = remote::auth_recover(
        &remote,
        &store,
        &library,
        &secret.to_hex(),
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    .expect("`capsule auth recover` completes")
    .workspace;
    assert_eq!(recovered.user_id(), a.user_id, "the server's id for A");
    assert_eq!(
        recovered.user_ik_public(),
        a.workspace.user_ik_public(),
        "the identity the server pinned for A"
    );
    assert_eq!(
        recovered.default_album_id(),
        a.workspace.default_album_id(),
        "A's master key"
    );
    assert_ne!(recovered.device_id(), a.workspace.device_id());

    // #625: the new device joined the account's directory rather than replacing it. A had
    // published its own; the command fetched it, appended the new device and published at
    // stored + 1, keeping every device A listed.
    let stored = a.directory();
    let republished = a
        .directory_client(&server)
        .fetch(a.user_id, &a.workspace.user_ik_public())
        .await
        .expect("the account's directory fetches and verifies under A's identity key");
    assert_eq!(
        republished.core.directory_version,
        stored.core.directory_version + 2,
        "the recovery published the device, then the recovery key nothing had named yet"
    );
    assert_eq!(
        republished
            .core
            .recovery
            .as_ref()
            .map(|recovery| &recovery.anchor),
        escrow.write.as_ref().map(|write| &write.recovery)
    );
    for device in &stored.core.devices {
        assert_eq!(
            republished.device(&device.device_id),
            Some(device),
            "every device the account already had survives the recovery's publish"
        );
    }
    assert!(
        republished.device(&recovered.device_id()).is_some(),
        "and the recovered device is listed"
    );
    assert_eq!(
        republished.core.devices.len(),
        stored.core.devices.len() + 1
    );
    assert_eq!(
        recovered.device_directory(),
        &republished,
        "the recovered library adopted the directory it published"
    );
    let device = recovered.device_id();
    drop(recovered);

    // It is a real library: it reopens under the passphrase chosen for it, holding the
    // account's directory rather than the version-1 one it was created with.
    let reopened = Workspace::open(&library, PASSPHRASE, FAST_KDF)
        .expect("the recovered library reopens under its new passphrase");
    assert_eq!(reopened.user_id(), a.user_id);
    assert_eq!(reopened.device_id(), device);
    assert_eq!(reopened.device_directory(), &republished);
}

/// **`capsule auth recover` when the directory join fails** (#625): the account's directory cannot
/// be reached once the escrow is open. The library the recovery created is removed, leaving the
/// path as it was — absent when the command made it, empty when the user did — so rerunning the
/// command is the retry.
///
/// Before that, a library whose identity key is not the account's is refused twice: by
/// `capsule auth escrow` before a secret is minted (#656), and by the server when its escrow is
/// sent all the same (#1444). A recovery can therefore not open an identity the account's directory
/// does not verify under.
#[tokio::test]
async fn e2e_case_6_a_recovery_whose_directory_join_fails_leaves_nothing_behind() {
    let server = Server::boot().await;
    // Registers the account and publishes a directory under this library's identity key.
    let mut account = Device::register(&server, "cli-recover-join").await;

    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let signed_in = account.login_again(&server).await;
    store
        .save(&signed_in.export().await.expect("a live session exports"))
        .expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };

    // A second, unrelated library holds its own identity key for the same account.
    let root = tempfile::tempdir().expect("a library root");
    let mut other =
        Workspace::create_with_params(root.path(), PASSPHRASE, FAST_KDF).expect("a CLI library");
    assert_ne!(other.user_ik_public(), account.workspace.user_ik_public());
    let minted_id = other.user_id();
    let recovery =
        RecoveryClient::new(signed_in.clone(), server.base_url()).expect("the API root parses");

    // #656: `capsule auth escrow` refuses it before a secret is minted, and writes nothing.
    let Err(foreign) = remote::auth_escrow(
        &remote,
        &store,
        &mut other,
        Replace::No,
        DeviceTier::LowRam,
        |_| {
            panic!("a library whose key the account's directory is not signed under sees no secret")
        },
    )
    .await
    else {
        panic!("the account's directory does not verify under this library's identity key");
    };
    assert!(
        matches!(
            foreign,
            RemoteError::Directory(DirectoryError::UntrustedSignature)
        ),
        "got {foreign:?}"
    );
    assert_eq!(
        foreign.error_code(),
        Some("error.directory.untrusted_signature"),
        "the CLI localizes the refusal through its catalog code"
    );
    assert_eq!(other.user_id(), minted_id, "the library is not rebound");
    assert!(matches!(
        recovery.fetch_escrow().await,
        Err(RecoveryError::NotEnrolled)
    ));

    // The library whose key the directory is signed under passes the same check.
    let mut shown = String::new();
    remote::auth_escrow(
        &remote,
        &store,
        &mut account.workspace,
        Replace::No,
        DeviceTier::LowRam,
        |secret| {
            shown = secret.to_hex();
            true
        },
    )
    .await
    .expect("the directory verifies under the anchoring library's key");

    // The other library's escrow, sent over the SDK directly: the server refuses it.
    other
        .bind_account_id(account.user_id)
        .expect("a library without assets binds");
    let foreign = other
        .sign_root_escrow(b"another secret", FAST_KDF, 2, None)
        .expect("the master key wraps");
    let refused = recovery
        .store_escrow(&foreign)
        .await
        .expect_err("the account's keys did not sign it");
    assert!(
        matches!(refused, RecoveryError::Unproven { .. }),
        "got {refused:?}"
    );
    // The same server, whose directory does not answer.
    let remote = RemoteConfig {
        auth_endpoint: format!("{}/nowhere", server.base_url()),
        ..remote
    };

    // The command makes the root: a failed join removes it.
    let created = home.path().join("recovered");
    let Err(refused) =
        remote::auth_recover(&remote, &store, &created, &shown, PASSPHRASE, FAST_KDF).await
    else {
        panic!("the account's directory cannot be reached");
    };
    assert!(
        matches!(refused, RemoteError::Directory(_)),
        "got {refused:?}"
    );
    assert!(
        !created.exists(),
        "the library the recovery created is gone"
    );

    // The user made the root: it stays, empty, as it was.
    let made = home.path().join("made-by-the-user");
    std::fs::create_dir(&made).expect("an empty directory");
    let Err(refused) =
        remote::auth_recover(&remote, &store, &made, &shown, PASSPHRASE, FAST_KDF).await
    else {
        panic!("the account's directory still cannot be reached");
    };
    assert!(
        matches!(refused, RemoteError::Directory(_)),
        "got {refused:?}"
    );
    assert!(made.is_dir(), "the user's directory stays");
    assert_eq!(
        std::fs::read_dir(&made).expect("it reads").count(),
        0,
        "and holds nothing the recovery wrote"
    );

    // Nothing was published: the account's directory is still the one it had.
    assert_eq!(
        account
            .directory_client(&server)
            .fetch(account.user_id, &account.workspace.user_ik_public())
            .await
            .expect("the account's directory still verifies under its own key"),
        account.directory()
    );
}

/// **`capsule auth escrow`** then **`capsule auth recover`** (#624): a library the CLI created
/// — carrying its own minted account id — is set up for recovery by the CLI, and the CLI
/// recovers it on a new machine from the secret the escrow command showed and nothing else.
///
/// Every refusal is driven first and shown to store nothing: a library that already holds
/// assets cannot be rebound, and a failed type-back gate writes nothing. Then the setup, the
/// refusal of a second setup without `--replace`, the recovery, and a `--replace` that retires
/// the first secret.
#[tokio::test]
async fn e2e_case_6_the_cli_escrow_command_sets_up_what_recover_restores() {
    let server = Server::boot().await;
    // A fresh CLI library, with its own minted id.
    let root = tempfile::tempdir().expect("a library root");
    let mut library =
        Workspace::create_with_params(root.path(), PASSPHRASE, FAST_KDF).expect("a CLI library");
    let minted_id = library.user_id();
    // Its account, for which nothing has published a directory: the escrow publishes the
    // account's first (#920).
    let (signed_in, account_id) = register_without_a_directory(&server, &library).await;
    assert_ne!(minted_id, account_id);

    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    store
        .save(&signed_in.export().await.expect("a live session exports"))
        .expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let recovery =
        RecoveryClient::new(signed_in.clone(), server.base_url()).expect("the API root parses");

    // The account is anchored to the first library's key, so it does not take the id of another
    // library, whatever that one holds.
    let used_root = tempfile::tempdir().expect("a library root");
    let mut used = Workspace::create_with_params(used_root.path(), PASSPHRASE, FAST_KDF)
        .expect("a CLI library");
    let album = used.default_album_id();
    used.ensure_album(album, "Imports")
        .expect("the default album's keys exist");
    let jpeg = used_root.path().join("keepsake.jpg");
    std::fs::write(&jpeg, synthetic_jpeg()).expect("the fixture writes");
    used.import_asset(album, &jpeg).expect("the file imports");
    // Refused before a secret is minted: the user is never shown one the bind would discard.
    let Err(rebind) = remote::auth_escrow(
        &remote,
        &store,
        &mut used,
        Replace::No,
        DeviceTier::LowRam,
        |_| panic!("another library is refused before a recovery secret is shown"),
    )
    .await
    else {
        panic!("an account does not take the id of a library it was not registered for");
    };
    assert!(
        matches!(
            &rebind,
            RemoteError::Auth(error)
                if error.error_code() == Some("error.directory.identity_mismatch")
        ),
        "got {rebind:?}"
    );
    assert_ne!(used.user_id(), account_id);

    // The type-back gate failing stores no escrow. The library is bound and listed by then, which
    // `capsule auth register` does without an escrow too.
    let Err(unconfirmed) = remote::auth_escrow(
        &remote,
        &store,
        &mut library,
        Replace::No,
        DeviceTier::LowRam,
        |_| false,
    )
    .await
    else {
        panic!("an unconfirmed secret is not stored");
    };
    assert!(
        matches!(unconfirmed, RemoteError::RecoverySecretNotConfirmed),
        "got {unconfirmed:?}"
    );
    assert_eq!(library.user_id(), account_id, "the library is bound");
    assert!(matches!(
        recovery.fetch_escrow().await,
        Err(RecoveryError::NotEnrolled)
    ));

    // The setup: the secret is captured where the user would read it off the terminal.
    let mut shown = String::new();
    let setup = remote::auth_escrow(
        &remote,
        &store,
        &mut library,
        Replace::No,
        DeviceTier::LowRam,
        |secret| {
            shown = secret.to_hex();
            true
        },
    )
    .await
    .expect("`capsule auth escrow` completes");
    assert_eq!(setup.user_id, account_id, "the server's id for the account");
    assert!(!setup.replaced, "the account's first escrow");
    assert_eq!(library.user_id(), account_id, "the library is bound");
    // The escrow holds the sealed identity; the recovery below opening the account's identity key
    // is what proves it is this library's.
    assert_eq!(setup.effective_in, None);
    // #920: the account had no directory, so the escrow published the bound library's own, and
    // the server accepts what this device uploads.
    let directory = DirectoryClient::new(signed_in.clone(), &server.auth_base());
    let escrowed = directory
        .fetch(account_id, &library.user_ik_public())
        .await
        .expect("the escrow published the account's first directory");
    assert_eq!(&escrowed, library.device_directory());
    assert!(escrowed.device(&library.device_id()).is_some());
    assert!(
        escrowed.core.recovery.is_some(),
        "it names the recovery key"
    );

    // A second setup without --replace would retire the secret just shown: refused, and the
    // secret is never minted.
    let Err(again) = remote::auth_escrow(
        &remote,
        &store,
        &mut library,
        Replace::No,
        DeviceTier::LowRam,
        |_| panic!("no secret is minted when an escrow is already stored"),
    )
    .await
    else {
        panic!("a stored escrow is not replaced without --replace");
    };
    assert!(
        matches!(again, RemoteError::EscrowAlreadyStored),
        "got {again:?}"
    );

    // The new machine: `capsule auth recover` with the secret the escrow command showed.
    let new_home = tempfile::tempdir().expect("a new machine");
    let recovered_root = new_home.path().join("recovered");
    let recovered = remote::auth_recover(
        &remote,
        &store,
        &recovered_root,
        &shown,
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    .expect("`capsule auth recover` opens what `capsule auth escrow` stored")
    .workspace;
    assert_eq!(recovered.user_id(), account_id);
    assert_eq!(recovered.user_ik_public(), library.user_ik_public());
    assert_eq!(recovered.default_album_id(), library.default_album_id());
    assert_ne!(recovered.device_id(), library.device_id());

    // #625: the recovery extended the directory the escrow published with the new device,
    // keeping the escrowed library's.
    let published = directory
        .fetch(account_id, &library.user_ik_public())
        .await
        .expect("the account's directory fetches and verifies");
    assert_eq!(
        published.core.directory_version,
        escrowed.core.directory_version + 1
    );
    assert_eq!(&published, recovered.device_directory());
    assert!(published.device(&recovered.device_id()).is_some());
    assert!(published.device(&library.device_id()).is_some());
    drop(recovered);

    // --replace alone waits: this library holds the account's keys, as a thief who has the device
    // would, and the first secret still opens the escrow. Every device is told, and that secret
    // stops the change.
    let waits = remote::auth_escrow(
        &remote,
        &store,
        &mut library,
        Replace::AfterWait,
        DeviceTier::LowRam,
        |_| true,
    )
    .await
    .expect("`capsule auth escrow --replace` completes");
    let seconds = waits.effective_in.expect("it waits");
    assert!(seconds > 6 * 86_400, "{seconds}");
    let report = remote::auth_recovery(&remote, &store, Some(&mut library))
        .await
        .expect("the standing reads");
    assert!(report.change_effective_in.is_some(), "{report:?}");
    let db = LocalDb::open(&home.path().join("sync.sqlite")).expect("a sync store");
    let synced = remote::sync(&remote, &store, &db, Some(&mut library), 10, false, false)
        .await
        .expect("the library syncs");
    let told = synced.recovery.expect("a sync says how recovery stands");
    assert!(told.change_effective_in.is_some(), "{told:?}");
    assert_eq!(told.change, None);

    let wrong = MintedSecret::generate().to_hex();
    let refused =
        remote::auth_recovery_cancel(&remote, &store, &mut library, &wrong, DeviceTier::LowRam)
            .await;
    assert!(matches!(refused, Err(RemoteError::WrongRecoverySecret)));
    let stopped =
        remote::auth_recovery_cancel(&remote, &store, &mut library, &shown, DeviceTier::LowRam)
            .await
            .expect("the current secret stops the change");
    assert_eq!(stopped.change_effective_in, None);
    let nothing =
        remote::auth_recovery_cancel(&remote, &store, &mut library, &shown, DeviceTier::LowRam)
            .await;
    assert!(matches!(nothing, Err(RemoteError::NoRecoveryChange)));

    // With the current secret the replacement is taken at once, and that secret stops opening it.
    let replaced = remote::auth_escrow(
        &remote,
        &store,
        &mut library,
        Replace::AtOnce { current: &shown },
        DeviceTier::LowRam,
        |_| true,
    )
    .await
    .expect("`capsule auth escrow --replace --current-secret` completes");
    assert_eq!(replaced.effective_in, None);
    let published = directory
        .fetch(account_id, &library.user_ik_public())
        .await
        .expect("the directory names the new recovery key");
    assert_eq!(
        published
            .core
            .recovery
            .expect("a recovery key")
            .changes
            .len(),
        2,
        "each change is signed by the key before it"
    );
    assert!(replaced.replaced, "the earlier escrow was displaced");
    let Err(stale) = remote::auth_recover(
        &remote,
        &store,
        &new_home.path().join("stale"),
        &shown,
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    else {
        panic!("the retired secret opens nothing");
    };
    assert!(
        matches!(stale, RemoteError::WrongRecoverySecret),
        "got {stale:?}"
    );
}

/// **#741: the album keys ride the escrow**, so a device recovered with `capsule auth recover`
/// restores the account's originals with `capsule restore` and nothing else.
///
/// Device A holds two albums — the default one and `Trip`, rotated twice — with an asset under
/// every epoch of both. `capsule auth escrow` stores every album's keys beside the escrow; each
/// rotation after that is re-escrowed by `capsule push` before the new epoch's asset is sent.
/// `capsule auth recover` onto a fresh library B then holds A's albums whole, so resolving the
/// default album mints nothing and B's own escrows match A's. A restore on B whose part file an
/// earlier, interrupted run left half-written resumes from it, and every original comes back
/// byte for byte.
#[tokio::test]
async fn e2e_case_6_a_recovered_device_restores_every_album_byte_for_byte() {
    let server = Server::boot().await;
    let mut a = Device::register(&server, "album-keys").await;
    let default_album = a.workspace.default_album_id();
    // Every imported original's bytes, by asset id: what the restore must write back.
    let mut sources: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let resumed_asset = import_into(&mut a, &mut sources, default_album, "home.jpg", 1);
    let trip = a
        .workspace
        .create_album("Trip")
        .expect("a second album is created");
    import_into(&mut a, &mut sources, trip, "trip-epoch-1.jpg", 2);

    // A's CLI: its own session store, signed in as the account.
    let home_a = tempfile::tempdir().expect("A's CLI home");
    let store_a = SessionStore::new(home_a.path().join("session.json"));
    store_a
        .save(&a.session.export().await.expect("a live session exports"))
        .expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let mut shown = String::new();
    remote::auth_escrow(
        &remote,
        &store_a,
        &mut a.workspace,
        Replace::No,
        DeviceTier::LowRam,
        |secret| {
            shown = secret.to_hex();
            true
        },
    )
    .await
    .expect("`capsule auth escrow` stores the escrow and every album's keys");
    let recovery =
        RecoveryClient::new(a.session.clone(), server.base_url()).expect("the API root parses");
    let escrowed = recovery
        .list_album_keys()
        .await
        .expect("the album key escrows list");
    let mut both = vec![default_album, trip];
    both.sort();
    assert_eq!(
        escrowed.iter().map(|e| e.album_id).collect::<Vec<_>>(),
        both,
        "one escrow per album"
    );

    // Rotations after the setup: each push escrows the new epoch before its asset leaves. Each
    // epoch is pushed before the album rotates past it, because invariant 18 refuses a create
    // below the album's highest accepted epoch, and this is about the escrow.
    let pushed = remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
        .await
        .expect("the push runs");
    assert_eq!(
        pushed.album_keys_escrowed, 0,
        "the setup escrowed every album"
    );
    assert_eq!(pushed.verified_assets, sources.len(), "{pushed:#?}");
    for (epoch, seed) in [(2_u8, 3_u8), (3, 4)] {
        a.workspace
            .rotate_epoch(trip, &FeedRecords::default())
            .expect("the album rotates");
        import_into(
            &mut a,
            &mut sources,
            trip,
            &format!("trip-epoch-{epoch}.jpg"),
            seed,
        );
        let pushed = remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
            .await
            .expect("the push runs");
        assert_eq!(
            pushed.album_keys_escrowed, 1,
            "epoch {epoch}: only the rotated album was stale"
        );
        assert_eq!(pushed.verified_assets, sources.len(), "{pushed:#?}");
        assert!(
            pushed
                .outcomes
                .iter()
                .all(|o| o.status == AssetPushStatus::Verified),
            "{pushed:#?}"
        );
    }
    let again = remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
        .await
        .expect("a second push runs");
    assert_eq!(again.album_keys_escrowed, 0, "every escrow is current");

    // Machine B: its own CLI home, signed in as the account, and `capsule auth recover`.
    let home_b = tempfile::tempdir().expect("B's CLI home");
    let store_b = SessionStore::new(home_b.path().join("session.json"));
    store_b
        .save(
            &a.login_again(&server)
                .await
                .export()
                .await
                .expect("a live session exports"),
        )
        .expect("the session persists");
    let recovered_root = home_b.path().join("library");
    let mut b = remote::auth_recover(
        &remote,
        &store_b,
        &recovered_root,
        &shown,
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    .expect("`capsule auth recover` opens the account with its albums")
    .workspace;
    // The listing order is each workspace's own album recency, which B need not share with A at
    // this point; what recovery owes is the same albums under the same names.
    let album_set = |w: &Workspace| w.albums().into_iter().collect::<BTreeSet<_>>();
    assert_eq!(
        album_set(&b),
        album_set(&a.workspace),
        "every album, by name"
    );

    // What every later command does first: resolve the default album. It is A's, not a new one.
    b.ensure_album(default_album, "Imports")
        .expect("the default album resolves");
    let held: BTreeMap<Uuid, Vec<u8>> = recovery
        .list_album_keys()
        .await
        .expect("the album key escrows list")
        .into_iter()
        .map(|e| (e.album_id, e.blob))
        .collect();
    let plan = b.plan_album_key_escrows(&held).expect("B's albums compare");
    assert!(
        plan.to_store.is_empty() && plan.uncovered.is_empty(),
        "B holds exactly the keys A escrowed, every epoch of every album"
    );

    // An earlier restore on B was cut off partway through one original: its staging file holds
    // the plaintext of that original's first STREAM chunk.
    let out = tempfile::tempdir().expect("a restore directory");
    let bundle = a
        .workspace
        .upload_bundle(&resumed_asset)
        .expect("the asset's bundle");
    let staging = out.path().join(STAGING_DIR);
    std::fs::create_dir_all(&staging).expect("the staging directory");
    std::fs::write(
        staging.join(fetch_staging_name(
            &resumed_asset,
            &bundle.ciphertext_hash.to_hex(),
        )),
        &sources[&resumed_asset.to_string()][..PLAINTEXT_CHUNK],
    )
    .expect("the staging file writes");

    let options = RestoreOptions {
        scope: RestoreScope::Library,
        out: out.path().to_path_buf(),
        connection: ConnectionClass::Unmetered,
        range_window: RESTORE_RANGE_WINDOW,
    };
    let restored = remote::restore(&remote, &store_b, &b, &options)
        .await
        .expect("`capsule restore` runs on the recovered device");
    assert_eq!(restored.assets, sources.len(), "{restored:#?}");
    assert_eq!(restored.restored, sources.len(), "{restored:#?}");
    assert_eq!(restored.failed, 0, "{restored:#?}");
    assert_eq!(
        restored.resumed_bytes,
        (HEADER_LEN + CIPHERTEXT_CHUNK) as u64,
        "the interrupted original resumed from its staging file"
    );
    for outcome in &restored.outcomes {
        assert_eq!(outcome.status, AssetRestoreStatus::Restored, "{outcome:#?}");
        let written = std::fs::read(outcome.path.as_ref().expect("a restored path"))
            .expect("the restored original reads");
        assert!(
            written == sources[&outcome.asset_id],
            "{} did not restore byte for byte",
            outcome.asset_id
        );
        if outcome.asset_id == resumed_asset.to_string() {
            assert_eq!(
                outcome.resumed_bytes,
                (HEADER_LEN + CIPHERTEXT_CHUNK) as u64
            );
            assert_eq!(
                outcome.fetched_bytes,
                ciphertext_len(sources[&resumed_asset.to_string()].len() as u64)
                    - (HEADER_LEN + CIPHERTEXT_CHUNK) as u64,
                "only the bytes past the part file were fetched"
            );
        }
    }

    // B falls behind: A rotates `Trip` once more and pushes a photo of the new epoch, while B
    // imports one under the old epoch. B's next push must not replace A's escrow with its shorter
    // one, which would cost a later recovery the newest epoch: the recovery below still opens every
    // one of A's. It takes the new epoch from it, and
    // the photo the server refuses under the old epoch is sealed again and sent (#1491).
    let staged = home_b.path().join("stranded.jpg");
    std::fs::write(&staged, synthetic_jpeg()).expect("the fixture writes");
    let stranded = b.import_asset(trip, &staged).expect("B imports");
    a.workspace
        .rotate_epoch(trip, &FeedRecords::default())
        .expect("the album rotates");
    let staged = home_b.path().join("ahead.jpg");
    std::fs::write(&staged, synthetic_jpeg()).expect("the fixture writes");
    a.workspace.import_asset(trip, &staged).expect("A imports");
    remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
        .await
        .expect("A pushes the new epoch's escrow");
    let behind = remote::push(&remote, &store_b, &mut b, PushOptions::default())
        .await
        .expect("B's push runs");
    let sent = behind
        .outcomes
        .iter()
        .find(|o| o.asset_id == stranded.to_string())
        .expect("B's asset is reported");
    assert_eq!(sent.status, AssetPushStatus::Verified, "{sent:#?}");
    assert!(sent.resealed, "{sent:#?}");

    // Both then rotate on their own: B's epoch 5 is not A's. The escrow is left as A wrote it, and
    // B's asset in that album is held back rather than sent under a key no recovery could find.
    a.workspace
        .rotate_epoch(trip, &FeedRecords::default())
        .expect("A rotates");
    remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
        .await
        .expect("A escrows its epoch");
    b.rotate_epoch(trip, &FeedRecords::default())
        .expect("B rotates on its own");
    let staged = home_b.path().join("diverged.jpg");
    std::fs::write(&staged, synthetic_jpeg()).expect("the fixture writes");
    let held_back = b.import_asset(trip, &staged).expect("B imports");
    let diverged = remote::push(&remote, &store_b, &mut b, PushOptions::default())
        .await
        .expect("B's push runs");
    assert_eq!(diverged.album_keys_escrowed, 0);
    let outcome = diverged
        .outcomes
        .iter()
        .find(|o| o.asset_id == held_back.to_string())
        .expect("B's asset is reported");
    assert_eq!(outcome.status, AssetPushStatus::Failed, "{outcome:#?}");
    assert_eq!(
        outcome.error.as_ref().map(|e| e.kind),
        Some("album_keys_not_escrowed")
    );

    // A recovery from what the server holds still has every one of A's epochs.
    let home_c = tempfile::tempdir().expect("C's CLI home");
    let c = remote::auth_recover(
        &remote,
        &store_b,
        &home_c.path().join("library"),
        &shown,
        PASSPHRASE,
        FAST_KDF,
    )
    .await
    .expect("a second recovery opens the account")
    .workspace;
    let a_escrows: BTreeMap<Uuid, Vec<u8>> = a
        .workspace
        .albums()
        .into_iter()
        .map(|(id, _)| (id, a.workspace.album_key_escrow(&id).expect("A seals")))
        .collect();
    let plan = c
        .plan_album_key_escrows(&a_escrows)
        .expect("C's albums compare");
    assert!(
        plan.to_store.is_empty() && plan.uncovered.is_empty(),
        "C holds exactly A's albums, its newest epoch included"
    );
}

/// D1 of #1532's review: `capsule push`, `sync`, a revocation, the scheduled rotation, and a
/// restore. Device A made every photo but one. Device B has only synced them when A is revoked, so
/// nobody admits A's photos by itself any more, and the rotation on B has to. A sync into a fresh
/// store and a restore then still show all of them, the one A edited included.
#[tokio::test]
async fn e2e_case_6_a_rotation_keeps_the_photos_of_a_revoked_device() {
    let server = Server::boot().await;
    let mut a = Device::register(&server, "revoked-maker").await;
    let album = a.workspace.default_album_id();
    let mut sources: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    import_into(&mut a, &mut sources, album, "plain.jpg", 1);
    let edited = import_into(&mut a, &mut sources, album, "edited.jpg", 2);
    let home = tempfile::tempdir().expect("the CLI homes");
    let store_a = SessionStore::new(home.path().join("a.json"));
    let session = a.session.export().await.expect("a live session exports");
    store_a.save(&session).expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let mut shown = String::new();
    let show = |secret: &MintedSecret| {
        shown = secret.to_hex();
        true
    };
    remote::auth_escrow(
        &remote,
        &store_a,
        &mut a.workspace,
        Replace::No,
        DeviceTier::LowRam,
        show,
    )
    .await
    .expect("the account is escrowed");
    for _ in 0..2 {
        // The first run sends the creates. The edit goes with the second.
        remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
            .await
            .expect("A pushes");
        a.workspace
            .set_caption(&edited, "the harbour")
            .expect("A edits");
    }

    let store_b = SessionStore::new(home.path().join("b.json"));
    let signed_in = a.login_again(&server).await;
    let session = signed_in.export().await.expect("a live session exports");
    store_b.save(&session).expect("the session persists");
    let root = home.path().join("library");
    let mut b = remote::auth_recover(&remote, &store_b, &root, &shown, PASSPHRASE, FAST_KDF)
        .await
        .expect("B joins the account")
        .workspace;
    let sync_into = async |name: &str, b: &mut Workspace| {
        let db = LocalDb::open(&home.path().join(name)).expect("a sync store");
        remote::sync(&remote, &store_b, &db, Some(b), 10, false, false)
            .await
            .expect("B syncs")
    };
    let seen = sync_into("before.sqlite", &mut b).await;
    assert!(seen.unverified.is_empty() && seen.applied == 2, "{seen:#?}");
    let library = seen.library.expect("a sync brings the library up to date");
    assert_eq!((library.applied, library.originals), (2, 2), "{library:#?}");
    let staged = home.path().join("own.jpg");
    std::fs::write(&staged, synthetic_jpeg()).expect("the fixture writes");
    let own = b.import_asset(album, &staged).expect("B imports");
    sources.insert(own.to_string(), synthetic_jpeg());

    let push_at = async |days: i64, b: &mut Workspace| {
        let run = remote::PushRun {
            rotate_at: Some(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * days)),
            ..remote::PushRun::default()
        };
        remote::push_run(&remote, &store_b, b, PushOptions::default(), run)
            .await
            .expect("B pushes")
    };
    // The first run starts B's count, and at the second the album is due. A is live, so it waits.
    push_at(0, &mut b).await;
    let pushed = push_at(31, &mut b).await;
    assert_eq!(pushed.rotated_albums, 0, "{pushed:#?}");
    assert!(pushed.waiting_rotations.is_empty(), "{pushed:#?}");

    revoke_all_but(&b, &server, signed_in, &shown).await;

    let pushed = push_at(31, &mut b).await;
    assert!(pushed.waiting_rotations.is_empty(), "{pushed:#?}");
    assert_eq!(pushed.rotated_albums, 1, "{pushed:#?}");

    let seen = sync_into("after.sqlite", &mut b).await;
    assert!(seen.unverified.is_empty() && seen.applied == 3, "{seen:#?}");
    let out = tempfile::tempdir().expect("a restore directory");
    let options = RestoreOptions {
        scope: RestoreScope::Library,
        out: out.path().to_path_buf(),
        connection: ConnectionClass::Unmetered,
        range_window: RESTORE_RANGE_WINDOW,
    };
    let restored = remote::restore(&remote, &store_b, &b, &options)
        .await
        .expect("B restores");
    assert_eq!(
        (restored.restored, restored.failed),
        (3, 0),
        "{restored:#?}"
    );
    for outcome in &restored.outcomes {
        let path = outcome.path.as_ref().expect("a restored path");
        let written = std::fs::read(path).expect("the restored original reads");
        assert!(written == sources[&outcome.asset_id]);
    }
}

/// The account revokes every device but `b`, by the recovery secret as it was `shown`.
async fn revoke_all_but(b: &Workspace, server: &Server, session: Session, shown: &str) {
    let recovery =
        RecoveryClient::new(session.clone(), server.base_url()).expect("the API root parses");
    let escrow = recovery.fetch_escrow().await.expect("the escrow");
    let secret = &remote::recovery_secret_candidates(shown)[0];
    let master = capsule_core::backup::recover_master_key(escrow.blob(), secret)
        .expect("the recovery secret opens the escrow");
    let account = Account::open_sealed_identity(
        &MasterKey::from_bytes(*master),
        b.user_id(),
        &b.sealed_identity(),
    )
    .expect("the identity key")
    .key;
    let mut core = b.device_directory().core.clone();
    core.directory_version += 1;
    for device in &mut core.devices {
        if device.device_id != b.device_id() {
            device.revoked_at = Some(jiff::Timestamp::now().to_string());
        }
    }
    DirectoryClient::new(session, &server.auth_base())
        .publish(&core.sign(&account), &b.user_ik_public())
        .await
        .expect("the revocation is published");
}

/// #1784: a photo that a device sent and another one closed the epoch without waits for the user
/// once the first device is revoked. `capsule album late` lists it, admits it by its id, and the
/// next sync brings it into the library.
#[tokio::test]
async fn e2e_case_6_a_late_photo_of_a_revoked_device_waits_for_the_user() {
    use capsule_cli::album::late::{self, LateError};

    let server = Server::boot().await;
    let mut a = Device::register(&server, "late-maker").await;
    let album = a.workspace.default_album_id();
    let mut sources: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    import_into(&mut a, &mut sources, album, "early.jpg", 1);
    let home = tempfile::tempdir().expect("the CLI homes");
    let store_a = SessionStore::new(home.path().join("a.json"));
    let session = a.session.export().await.expect("a live session exports");
    store_a.save(&session).expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let mut shown = String::new();
    let show = |secret: &MintedSecret| {
        shown = secret.to_hex();
        true
    };
    remote::auth_escrow(
        &remote,
        &store_a,
        &mut a.workspace,
        Replace::No,
        DeviceTier::LowRam,
        show,
    )
    .await
    .expect("the account is escrowed");
    let push = async |a: &mut Device| {
        remote::push(&remote, &store_a, &mut a.workspace, PushOptions::default())
            .await
            .expect("A pushes")
    };
    push(&mut a).await;

    let store_b = SessionStore::new(home.path().join("b.json"));
    let signed_in = a.login_again(&server).await;
    let session = signed_in.export().await.expect("a live session exports");
    store_b.save(&session).expect("the session persists");
    let root = home.path().join("library");
    let mut b = remote::auth_recover(&remote, &store_b, &root, &shown, PASSPHRASE, FAST_KDF)
        .await
        .expect("B joins the account")
        .workspace;
    let db = LocalDb::open(&home.path().join("b.sqlite")).expect("a sync store");
    let sync = async |b: &mut Workspace| {
        remote::sync(&remote, &store_b, &db, Some(b), 10, false, false)
            .await
            .expect("B syncs")
    };
    sync(&mut b).await;

    // B closes the epoch over what it has read, and A's last photo is on the server by then.
    let photo = import_into(&mut a, &mut sources, album, "late.jpg", 2);
    push(&mut a).await;
    b.rotate_epoch(album, &FeedRecords::default())
        .expect("B rotates");
    revoke_all_but(&b, &server, signed_in, &shown).await;

    let seen = sync(&mut b).await;
    let held: Vec<_> = seen
        .unverified
        .iter()
        .map(|held| &held.reason[..])
        .collect();
    assert_eq!(held, ["not_admitted"], "{seen:#?}");
    let waiting = late::list(&b, &db).await.expect("the store reads");
    let [late] = &waiting[..] else {
        panic!("{waiting:#?}");
    };
    assert_eq!((late.asset_id, late.album_id), (photo, album));
    assert!(!late.in_library);
    assert_eq!(late.records[0].device_id, a.workspace.device_id());

    let admitted = late::admit(&remote, &store_b, &mut b, &db, photo).await;
    assert_eq!(admitted.expect("the photo is admitted"), 1);
    assert_eq!(late::list(&b, &db).await.expect("the store reads"), []);
    let again = late::admit(&remote, &store_b, &mut b, &db, photo).await;
    assert!(matches!(again, Err(LateError::NothingWaits(id)) if id == photo));
    let library = sync(&mut b).await.library.expect("a library was open");
    assert_eq!((library.applied, library.originals), (1, 1), "{library:#?}");
    let read = b.read_plaintext(&photo).expect("B holds the original");
    assert!(read == sources[&photo.to_string()]);
}

/// Import a distinct original seeded by `seed` into `album` on `device`, recording its bytes in
/// `sources` under the new asset's id. Past one STREAM chunk, so a half-written part file is a
/// real prefix to resume from.
fn import_into(
    device: &mut Device,
    sources: &mut BTreeMap<String, Vec<u8>>,
    album: Uuid,
    name: &str,
    seed: u8,
) -> Uuid {
    let mut bytes = synthetic_jpeg();
    bytes.extend(std::iter::repeat_n(seed, 64 * 1024 + usize::from(seed)));
    let path = device.staging.path().join(name);
    std::fs::write(&path, &bytes).expect("the fixture writes");
    let asset = device
        .workspace
        .import_asset(album, &path)
        .expect("the file imports");
    sources.insert(asset.to_string(), bytes);
    asset
}

/// Register a fresh account for `library` and read its server id, publishing no device directory
/// for it: what a registration cut off before its publish leaves behind, unlike
/// [`Device::register`].
async fn register_without_a_directory(server: &Server, library: &Workspace) -> (Session, Uuid) {
    let email = format!("cli-escrow-{}@e2e.capsule.test", Uuid::now_v7().simple());
    let auth = AuthClient::new(&server.auth_base()).expect("the auth base parses");
    let server_id = auth
        .sign_in_options()
        .await
        .expect("server-info answers")
        .server_id;
    let session = auth
        .register(
            &email,
            PASSWORD,
            &library.registration_proof(&server_id, &email),
        )
        .await
        .expect("a fresh account registers");
    let profile = AuthenticatedClient::new(server.base_url(), session.clone())
        .expect("the API root parses")
        .get_profile(capsule_sdk::rest::GetProfileParamsRequired {
            x_capsule_protocol: PROTOCOL_VERSION.into(),
        })
        .await
        .expect("the profile answers")
        .into_inner();
    let user_id = Uuid::parse_str(&profile.user_id).expect("the account id is a UUID");
    (session, user_id)
}
