//! **E2E case 20** — one device adds another to the account (#1514, #1582), through the commands'
//! own code: `capsule device add` and `capsule device join`, at the same time, over the server's
//! relay. The new device ends with a library that opens the account's photos.
//!
//! It is then listed, and removed again (#1579).
//!
//! Case 12 covers the relay itself and a relay that swaps the keys.

use std::path::PathBuf;
use std::sync::Mutex;

use capsule_cli::remote::devices::{
    Comparison, DeviceAdded, JoinCode, device_add, device_join, device_list, device_remove,
};
use capsule_cli::remote::{self, PushOptions, RemoteConfig, RemoteError};
use capsule_cli::restore::{RESTORE_RANGE_WINDOW, RestoreOptions, RestoreScope};
use capsule_cli::session::SessionStore;
use capsule_e2e::{Device, FAST_KDF, PASSPHRASE, Server};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::net::ConnectionClass;
use tempfile::TempDir;
use tokio::sync::oneshot;

const NEW_PASSPHRASE: &[u8] = b"the new device's own passphrase";

struct Scene {
    server: Server,
    remote: RemoteConfig,
    home: TempDir,
    owner: Device,
    owner_store: SessionStore,
    new_store: SessionStore,
}

impl Scene {
    /// An account with one pushed photo, and a second machine that is signed in to it.
    async fn set() -> Self {
        let server = Server::boot().await;
        let mut owner = Device::register(&server, "adds-a-device").await;
        owner.import_jpeg("one.jpg");
        let home = tempfile::tempdir().expect("the CLI home");
        let owner_store = SessionStore::new(home.path().join("owner.json"));
        let new_store = SessionStore::new(home.path().join("new.json"));
        let session = owner.session.export().await.expect("a live session");
        owner_store.save(&session).expect("the session persists");
        let session = owner.login_again(&server).await;
        let session = session.export().await.expect("a live session");
        new_store.save(&session).expect("the session persists");
        let remote = RemoteConfig {
            auth_endpoint: server.auth_base(),
            sync_endpoint: server.base_url().to_owned(),
            upload_endpoint: server.upload_base(),
            albums_endpoint: server.albums_base(),
        };
        remote::push(
            &remote,
            &owner_store,
            &mut owner.workspace,
            PushOptions::default(),
        )
        .await
        .expect("the photo is pushed");
        Self {
            server,
            remote,
            home,
            owner,
            owner_store,
            new_store,
        }
    }

    fn new_root(&self) -> PathBuf {
        self.home.path().join("new-library")
    }

    /// Run both commands at once. Each side's user answers with its own argument, and the codes
    /// shown are returned.
    async fn ceremony(
        &mut self,
        (owner_agrees, new_agrees): (bool, bool),
        code: fn(&JoinCode) -> String,
    ) -> (
        Result<DeviceAdded, RemoteError>,
        Result<Workspace, RemoteError>,
        Vec<Comparison>,
    ) {
        let (tell, told) = oneshot::channel();
        let shown = Mutex::new(Vec::new());
        let note = |comparison: &Comparison, agrees: bool| {
            shown
                .lock()
                .expect("the steps lock")
                .push(comparison.clone());
            agrees
        };
        let root = self.new_root();
        let add = device_add(
            &self.remote,
            &self.owner_store,
            &mut self.owner.workspace,
            |issued| tell.send(code(issued)).expect("the other side listens"),
            |comparison| note(comparison, owner_agrees),
        );
        let join = async {
            let code = told.await.expect("a code");
            device_join(
                &self.remote,
                &self.new_store,
                &root,
                NEW_PASSPHRASE,
                FAST_KDF,
                &code,
                |comparison| note(comparison, new_agrees),
            )
            .await
        };
        let (added, joined) = Box::pin(async { tokio::join!(add, join) }).await;
        (added, joined, shown.into_inner().expect("the steps lock"))
    }

    async fn published_devices(&self) -> usize {
        self.owner
            .directory_client(&self.server)
            .fetch(self.owner.user_id, &self.owner.workspace.user_ik_public())
            .await
            .expect("the published directory")
            .core
            .devices
            .len()
    }
}

#[tokio::test]
async fn e2e_case_20_a_device_added_by_another_opens_and_adds_photos() {
    let spellings: [fn(&JoinCode) -> String; 2] =
        [|code| code.code.clone(), |code| code.digits.clone()];
    for spelling in spellings {
        let mut scene = Box::pin(Scene::set()).await;
        let before = scene.published_devices().await;
        let (added, joined, shown) = scene.ceremony((true, true), spelling).await;
        let added = added.expect("the device is added");
        let library = joined.expect("the device joins");
        assert!(added.joined, "{added:?}");
        assert_eq!(added.device_id, library.device_id());
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].safety_code, shown[1].safety_code);
        assert_eq!(scene.published_devices().await, before + 1);
        assert_eq!(
            library.user_ik_public(),
            scene.owner.workspace.user_ik_public()
        );
        assert_eq!(
            library.default_album_id(),
            scene.owner.workspace.default_album_id()
        );
        assert_eq!(
            scene.owner.workspace.device_directory(),
            library.device_directory()
        );

        // It survives a restart under its own passphrase, and is refused under the other device's.
        drop(library);
        let root = scene.new_root();
        assert!(Workspace::open(&root, PASSPHRASE, FAST_KDF).is_err());
        let mut library =
            Workspace::open(&root, NEW_PASSPHRASE, FAST_KDF).expect("the library opens");

        // It reads what the account has, and the server takes what it adds.
        let out = tempfile::tempdir().expect("a restore directory");
        let options = RestoreOptions {
            scope: RestoreScope::Library,
            out: out.path().to_path_buf(),
            connection: ConnectionClass::Unmetered,
            range_window: RESTORE_RANGE_WINDOW,
        };
        let restored = remote::restore(&scene.remote, &scene.new_store, &library, &options)
            .await
            .expect("the restore runs");
        assert_eq!(
            (restored.restored, restored.failed),
            (1, 0),
            "{restored:#?}"
        );
        let staged = scene.home.path().join("two.jpg");
        std::fs::write(&staged, capsule_e2e::fixtures::synthetic_jpeg()).expect("a fixture");
        let album = library.default_album_id();
        library.import_asset(album, &staged).expect("an import");
        let pushed = remote::push(
            &scene.remote,
            &scene.new_store,
            &mut library,
            PushOptions::default(),
        )
        .await
        .expect("a push from the new device");
        assert_eq!(pushed.verified_assets, 1, "{pushed:#?}");
    }
}

/// Whichever of the two says no, nothing is signed and both are told.
#[tokio::test]
async fn e2e_case_20_a_code_not_confirmed_adds_nothing() {
    let mut scene = Box::pin(Scene::set()).await;
    let before = scene.published_devices().await;
    let own = scene.owner.workspace.device_directory().clone();
    for answers in [(false, true), (true, false)] {
        let (added, joined, _) = scene.ceremony(answers, |code| code.code.clone()).await;
        let (added, joined) = (
            added.expect_err("no device"),
            joined.err().expect("nor here"),
        );
        let (refused, told) = if answers.0 {
            (joined, added)
        } else {
            (added, joined)
        };
        assert!(
            matches!(refused, RemoteError::CodeNotConfirmed),
            "{refused:?}"
        );
        assert!(matches!(told, RemoteError::Enrollment(_)), "{told:?}");
        assert_eq!(scene.published_devices().await, before);
        assert_eq!(scene.owner.workspace.device_directory(), &own);
        assert!(!scene.new_root().exists(), "no library is left");
    }
}

#[tokio::test]
async fn e2e_case_20_a_code_of_another_account_is_refused_before_anything_is_revealed() {
    let mut scene = Box::pin(Scene::set()).await;
    let stranger = Device::register(&scene.server, "stranger").await;
    let session = stranger.session.export().await.expect("a live session");
    scene
        .new_store
        .save(&session)
        .expect("the session persists");
    let before = scene.published_devices().await;
    let (added, joined, shown) = scene
        .ceremony((true, true), |code| code.digits.clone())
        .await;
    assert!(added.is_err(), "{added:?}");
    assert_eq!(shown.len(), 0, "no code is compared");
    let error = joined.err().expect("a refusal");
    assert!(matches!(error, RemoteError::OtherAccount), "{error:?}");
    assert_eq!(scene.published_devices().await, before);
    assert!(!scene.new_root().exists());
}

/// The server refuses what a removed device adds, keeps what it added, and the account goes on.
#[tokio::test]
async fn e2e_case_20_a_removed_device_adds_nothing_more() {
    let mut scene = Box::pin(Scene::set()).await;
    let (added, joined, _) = scene.ceremony((true, true), |code| code.code.clone()).await;
    let device_id = added.expect("the device is added").device_id;
    let mut library = joined.expect("the device joins");
    let import = |library: &mut Workspace, name: &str| {
        let staged = scene.home.path().join(name);
        std::fs::write(&staged, capsule_e2e::fixtures::synthetic_jpeg()).expect("a fixture");
        let album = library.default_album_id();
        library.import_asset(album, &staged).expect("an import");
    };
    import(&mut library, "before.jpg");
    let options = PushOptions::default;
    let pushed = remote::push(&scene.remote, &scene.new_store, &mut library, options())
        .await
        .expect("a push before the removal");
    assert_eq!(pushed.verified_assets, 1, "{pushed:#?}");

    let owner = &mut scene.owner.workspace;
    let own = owner.device_id();
    let refused = device_remove(&scene.remote, &scene.owner_store, owner, own).await;
    assert!(refused.is_err(), "a device does not remove itself");
    for removed in [true, false] {
        let done = device_remove(&scene.remote, &scene.owner_store, owner, device_id)
            .await
            .expect("the device is removed");
        assert_eq!(done.removed, removed);
    }
    let listed = device_list(&scene.remote, &scene.owner_store, owner)
        .await
        .expect("the devices");
    let gone: Vec<_> = listed
        .iter()
        .filter(|device| device.removed_at.is_some())
        .map(|device| device.device_id)
        .collect();
    assert_eq!(gone, [device_id], "its entry stays: {listed:?}");

    import(&mut library, "after.jpg");
    let refused = remote::push(&scene.remote, &scene.new_store, &mut library, options()).await;
    let nothing_landed = refused.as_ref().map_or(true, |summary| {
        summary.uploaded_blobs == 0 && summary.indexed_assets == 0 && summary.failures().count() > 0
    });
    assert!(nothing_landed, "{refused:#?}");

    import(owner, "owner.jpg");
    let pushed = remote::push(&scene.remote, &scene.owner_store, owner, options())
        .await
        .expect("the owner goes on");
    assert_eq!(pushed.failures().count(), 0, "{pushed:#?}");
}
