//! **E2E case 19** — the owner replaces the account's keys after a device was copied (#1361, #1583).
//!
//! `capsule auth rotate-keys` is a row of steps, and a run may stop after any of them. Each test
//! here stops it after every step in turn and goes on in one of the two ways an owner can: by
//! running the command again on the same library, or by recovering onto a new machine with the
//! secret alone. Either way the account ends under new keys with every photo, and the keys the
//! thief has open nothing the server holds.

use capsule_cli::remote::new_keys::{self, KeyReplacement, Step};
use capsule_cli::remote::{self, PushOptions, RemoteConfig, RemoteError, Replace};
use capsule_cli::restore::{RESTORE_RANGE_WINDOW, RestoreOptions, RestoreScope};
use capsule_cli::session::SessionStore;
use capsule_core::crypto::keys::{Account, HybridVerifyingKey, MasterKey, PersistedAlbum};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::{Device, FAST_KDF, PASSPHRASE, Server};
use capsule_library::lifecycle::{SeenEscrow, Workspace};
use capsule_sdk::directory::{DirectoryClient, DirectoryError};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::recovery::RecoveryClient;
use tempfile::TempDir;

/// An account with two photos in two albums, set up for recovery, and what a thief copied of it.
struct Scene {
    server: Server,
    remote: RemoteConfig,
    home: TempDir,
    store: SessionStore,
    owner: Device,
    secret: String,
    stolen_master: MasterKey,
    stolen_identity: HybridVerifyingKey,
}

impl Scene {
    async fn set() -> Self {
        let server = Server::boot().await;
        let mut owner = Device::register(&server, "replaced-keys").await;
        owner.import_jpeg("home.jpg");
        let trip = owner.workspace.create_album("Trip").expect("an album");
        let staged = owner.staging.path().join("trip.jpg");
        std::fs::write(&staged, synthetic_jpeg()).expect("the fixture writes");
        owner
            .workspace
            .import_asset(trip, &staged)
            .expect("the photo imports");
        let home = tempfile::tempdir().expect("the CLI home");
        let store = SessionStore::new(home.path().join("owner.json"));
        let session = owner.session.export().await.expect("a live session");
        store.save(&session).expect("the session persists");
        let remote = RemoteConfig {
            auth_endpoint: server.auth_base(),
            sync_endpoint: server.base_url().to_owned(),
            upload_endpoint: server.upload_base(),
            albums_endpoint: server.albums_base(),
        };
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
        remote::push(
            &remote,
            &store,
            &mut owner.workspace,
            PushOptions::default(),
        )
        .await
        .expect("the photos are pushed");
        let (stolen_master, _) = open_backup(&owner, &server, &secret).await;
        let stolen_identity = owner.workspace.user_ik_public();
        Self {
            server,
            remote,
            home,
            store,
            owner,
            secret,
            stolen_master,
            stolen_identity,
        }
    }

    /// Run `steps` steps of the replacement, and stop as a killed process does: what is only in
    /// memory is gone, and the library is opened again from disk.
    async fn stop_after(&mut self, steps: usize) {
        let mut run = KeyReplacement::begin(
            &self.remote,
            self.owner.session.clone(),
            &self.owner.workspace,
            &self.secret,
            PASSPHRASE,
            FAST_KDF,
        )
        .await
        .expect("the replacement begins");
        let mut done = Vec::new();
        for _ in 0..steps {
            done.push(run.step(&mut self.owner.workspace).await.expect("a step"));
        }
        let all = [
            Step::Escrowed,
            Step::Published,
            Step::Taken,
            Step::Resealed,
            Step::Finished,
        ];
        assert_eq!(done, all[..steps]);
        let elsewhere = self.home.path().join(format!("spare-{steps}"));
        let spare = Workspace::create_with_params(&elsewhere, PASSPHRASE, FAST_KDF)
            .expect("a library to swap in");
        drop(std::mem::replace(&mut self.owner.workspace, spare));
        self.owner.workspace = Workspace::open(self.owner.root.path(), PASSPHRASE, FAST_KDF)
            .expect("the library opens again");
    }

    /// Recover onto a new machine called `name`.
    async fn recover(&self, name: &str) -> Result<(Workspace, SessionStore), RemoteError> {
        let store = SessionStore::new(self.home.path().join(format!("{name}.json")));
        let session = self.owner.login_again(&self.server).await;
        let session = session.export().await.expect("a live session");
        store.save(&session).expect("the session persists");
        let root = self.home.path().join(name);
        let library = remote::auth_recover(
            &self.remote,
            &store,
            &root,
            &self.secret,
            PASSPHRASE,
            FAST_KDF,
        )
        .await?
        .workspace;
        Ok((library, store))
    }

    /// The server serves nothing that the stolen keys open or that is signed by them.
    async fn assert_thief_is_out(&self) {
        let session = self.owner.login_again(&self.server).await;
        let recovery =
            RecoveryClient::new(session, self.server.base_url()).expect("the API root parses");
        let backup = recovery.fetch_escrow().await.expect("the backup");
        let sealed = backup.sealed_identity().expect("a sealed identity");
        let user_id = self.owner.user_id;
        assert!(Account::open_sealed_identity(&self.stolen_master, user_id, sealed).is_err());
        let (master, identity) = open_backup(&self.owner, &self.server, &self.secret).await;
        assert!(identity.replaced.unfinished.is_none());
        let albums = recovery.list_album_keys().await.expect("the album keys");
        assert_eq!(albums.len(), 2);
        for album in &albums {
            let open = |key| PersistedAlbum::open_escrow(&album.blob, key, album.album_id);
            assert!(open(&self.stolen_master).is_err());
            assert!(open(&master).is_ok());
        }
        // The owner's first session ended with the old keys.
        let session = self.owner.login_again(&self.server).await;
        let directory = DirectoryClient::new(session, &self.server.auth_base());
        assert!(matches!(
            directory.fetch(user_id, &self.stolen_identity).await,
            Err(DirectoryError::UntrustedSignature)
        ));
        directory
            .fetch(user_id, &identity.key.verifying_key())
            .await
            .expect("the directory is under the new key");
    }

    /// `library` writes back both photos from the server.
    async fn assert_restores(&self, library: &Workspace, store: &SessionStore) {
        let out = tempfile::tempdir().expect("a restore directory");
        let options = RestoreOptions {
            scope: RestoreScope::Library,
            out: out.path().to_path_buf(),
            connection: ConnectionClass::Unmetered,
            range_window: RESTORE_RANGE_WINDOW,
        };
        let restored = remote::restore(&self.remote, store, library, &options)
            .await
            .expect("the restore runs");
        assert_eq!(
            (restored.restored, restored.failed),
            (2, 0),
            "{restored:#?}"
        );
    }
}

/// What the recovery secret opens on the server.
async fn open_backup(
    owner: &Device,
    server: &Server,
    secret: &str,
) -> (MasterKey, capsule_core::crypto::keys::AccountIdentity) {
    let session = owner.login_again(server).await;
    let recovery = RecoveryClient::new(session, server.base_url()).expect("the API root parses");
    let backup = recovery.fetch_escrow().await.expect("the backup");
    let secret = &remote::recovery_secret_candidates(secret)[0];
    let master = capsule_core::backup::recover_master_key(backup.blob(), secret)
        .expect("the secret opens the backup");
    let master = MasterKey::from_bytes(*master);
    let sealed = backup.sealed_identity().expect("a sealed identity");
    let identity = Account::open_sealed_identity(&master, owner.user_id, sealed)
        .expect("the master key opens the identity");
    (master, identity)
}

/// Run the command again after a stop at each point.
#[tokio::test]
async fn e2e_case_19_a_replacement_stopped_anywhere_is_finished_by_running_it_again() {
    for steps in 0..5 {
        let mut scene = Box::pin(Scene::set()).await;
        let (mut other, other_store) = scene.recover("other").await.expect("another device");
        scene.stop_after(steps).await;

        let session = scene.owner.login_again(&scene.server).await;
        let session = session.export().await.expect("a live session");
        scene.store.save(&session).expect("the session persists");
        let done = Box::pin(new_keys::auth_rotate_keys(
            &scene.remote,
            &scene.store,
            &mut scene.owner.workspace,
            &scene.secret,
            PASSPHRASE,
            FAST_KDF,
        ))
        .await
        .unwrap_or_else(|error| panic!("after {steps} steps: {error:?}"));
        assert_eq!(done.resumed, steps > 0, "{steps}: {done:?}");
        // The harness's own proposer device and the recovered one.
        let removed = if steps < 2 { 2 } else { 0 };
        assert_eq!(done.devices_removed, removed, "{steps}: {done:?}");
        // What the server could lose now is in the library, under the new keys.
        let library = &scene.owner.workspace;
        let copy = library.recovery_copy().expect("reads").expect("a copy");
        assert_eq!(
            library.seen_escrow().expect("reads"),
            Some(SeenEscrow::of(&copy.root))
        );
        let albums = library.restored_album_escrows(&[]).expect("signs");
        assert_eq!(albums.len(), 2, "{steps}");
        scene.assert_thief_is_out().await;

        // The library goes on: every album takes a new epoch, and a new photo is taken by the
        // server.
        let owner = &mut scene.owner;
        let pushed = remote::push(
            &scene.remote,
            &scene.store,
            &mut owner.workspace,
            PushOptions::default(),
        )
        .await
        .expect("a push after the change");
        assert_eq!(pushed.rotated_albums, 2, "{steps}: {pushed:#?}");
        owner.import_jpeg("after.jpg");
        let pushed = remote::push(
            &scene.remote,
            &scene.store,
            &mut owner.workspace,
            PushOptions::default(),
        )
        .await
        .expect("a push of a new photo");
        assert_eq!(pushed.album_keys_escrowed, 2, "{steps}: {pushed:#?}");
        assert_eq!(pushed.verified_assets, 3, "{steps}: {pushed:#?}");

        // The other device is signed out, and its keys are not the account's any more.
        let refused = remote::push(
            &scene.remote,
            &other_store,
            &mut other,
            PushOptions::default(),
        )
        .await;
        assert!(refused.is_err(), "{steps}: {refused:#?}");
    }
}

/// The library is lost after a stop at each point, and the secret alone brings the account back.
#[tokio::test]
async fn e2e_case_19_a_replacement_stopped_anywhere_is_finished_by_a_recovery() {
    for steps in 1..5 {
        let mut scene = Box::pin(Scene::set()).await;
        scene.stop_after(steps).await;
        let (mut recovered, store) = scene
            .recover("new")
            .await
            .unwrap_or_else(|error| panic!("after {steps} steps: {error:?}"));
        assert!(recovered.key_replacement_unfinished());
        assert_ne!(recovered.user_ik_public(), scene.stolen_identity);
        scene.assert_restores(&recovered, &store).await;

        let done = Box::pin(new_keys::auth_rotate_keys(
            &scene.remote,
            &store,
            &mut recovered,
            &scene.secret,
            PASSPHRASE,
            FAST_KDF,
        ))
        .await
        .unwrap_or_else(|error| panic!("after {steps} steps: {error:?}"));
        assert!(done.resumed);
        scene.assert_thief_is_out().await;
        scene.assert_restores(&recovered, &store).await;
    }
}

/// Everything a person can get wrong is refused before anything is changed.
#[tokio::test]
async fn e2e_case_19_a_wrong_secret_or_passphrase_changes_nothing() {
    let mut scene = Box::pin(Scene::set()).await;
    let session = scene.owner.login_again(&scene.server).await;
    let session = session.export().await.expect("a live session");
    scene.store.save(&session).expect("the session persists");
    let wrong_secret = "0".repeat(64);
    let secret = scene.secret.clone();
    for (secret, passphrase) in [
        (wrong_secret.as_str(), PASSPHRASE),
        (secret.as_str(), b"another passphrase".as_slice()),
    ] {
        let refused = Box::pin(new_keys::auth_rotate_keys(
            &scene.remote,
            &scene.store,
            &mut scene.owner.workspace,
            secret,
            passphrase,
            FAST_KDF,
        ))
        .await;
        assert!(
            matches!(
                refused,
                Err(RemoteError::WrongRecoverySecret | RemoteError::Lifecycle(_))
            ),
            "{refused:?}"
        );
    }
    assert_eq!(
        scene.owner.workspace.user_ik_public(),
        scene.stolen_identity
    );
    let (master, _) = open_backup(&scene.owner, &scene.server, &scene.secret).await;
    assert_eq!(master.as_bytes(), scene.stolen_master.as_bytes());
}
