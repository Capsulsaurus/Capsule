//! **E2E case 1** — auth → sync → client-side library query.
//!
//! Sign in → access token → the sync feed returns the account's entries → the client applies
//! them → a local SQLite query lists the expected album. The client leg is the CLI's own
//! orchestration (`capsule_cli::remote::{sync, list}`) over its migrated SQLite store, which
//! is what `capsule sync` and `capsule list` run; the SDK session is the one the CLI would have
//! persisted after `capsule auth login`.

use capsule_cli::db::LocalDb;
use capsule_cli::remote::{self, RemoteConfig};
use capsule_cli::session::SessionStore;
use capsule_e2e::push::{post_lifecycle_head, push_asset};
use capsule_e2e::{Device, FAST_KDF, PASSPHRASE, PROTOCOL_VERSION, Server};
use capsule_library::lifecycle::Workspace;

/// A CLI home of its own, signed in to the device's account.
async fn cli(
    server: &Server,
    device: &Device,
) -> (tempfile::TempDir, LocalDb, SessionStore, RemoteConfig) {
    // The CLI's state: a migrated SQLite store and the session `capsule auth login` persists —
    // a fresh sign-in on the account, not the registration session.
    let signed_in = device.login_again(server).await;
    let home = tempfile::tempdir().expect("a temp CLI home");
    let db = LocalDb::open_async(home.path().join("library.sqlite"))
        .await
        .expect("the CLI store opens and migrates");
    let store = SessionStore::new(home.path().join("session.json"));
    let persisted = signed_in.export().await.expect("a live session exports");
    store.save(&persisted).expect("the session persists");

    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
        protocol_version: PROTOCOL_VERSION.to_owned(),
    };
    (home, db, store, remote)
}

#[tokio::test]
async fn e2e_case_1_sign_in_sync_and_a_local_query_lists_the_album() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "cli-user").await;
    let asset = device.import_jpeg("first.jpg");
    push_asset(&device, &server, &asset).await;

    let (_home, db, store, remote) = cli(&server, &device).await;
    let summary = remote::sync(
        &remote,
        &store,
        &db,
        Some(&mut device.workspace),
        256,
        false,
        false,
    )
    .await
    .expect("`capsule sync` completes");
    assert_eq!(summary.applied, 1, "one entry applied: {summary:?}");
    assert_eq!(summary.albums, 1);
    assert!(!summary.dry_run);

    // The client-side library query lists the expected album and asset.
    let rows = remote::list(&db, false)
        .await
        .expect("`capsule list` answers");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        row.album_id,
        device.workspace.default_album_id().to_string().into_bytes()
    );
    assert_eq!(row.asset_id, asset.to_string().into_bytes());
    assert!(row.original_held);
    assert!(!row.tombstoned);

    // A second sync is a no-op — the cursor persisted with the page.
    let again = remote::sync(
        &remote,
        &store,
        &db,
        Some(&mut device.workspace),
        256,
        false,
        false,
    )
    .await
    .expect("a second sync completes");
    assert_eq!(again.applied, 0, "nothing new: {again:?}");
}

/// A client that first meets an asset at a later record walks its chain through the server back to
/// the `create`, and lists the asset because every record of it verifies.
#[tokio::test]
async fn an_edited_asset_is_listed_once_its_whole_chain_verifies() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "cli-chain").await;
    let asset = device.import_jpeg("first.jpg");
    push_asset(&device, &server, &asset).await;
    for caption in ["one", "two"] {
        device
            .workspace
            .set_caption(&asset, caption)
            .expect("the caption sets");
        post_lifecycle_head(&device, &server, &asset).await;
    }
    let (_home, db, store, remote) = cli(&server, &device).await;

    let summary = remote::sync(
        &remote,
        &store,
        &db,
        Some(&mut device.workspace),
        256,
        false,
        false,
    )
    .await
    .expect("`capsule sync` completes");

    assert!(summary.unverified.is_empty(), "{summary:?}");
    let rows = remote::list(&db, false).await.expect("the listing");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].asset_id, asset.to_string().into_bytes());
}

/// A dry run leaves the library's device directory as it was, on disk and in the open library, and
/// the real run after it stores the one the account publishes.
#[tokio::test]
async fn a_dry_run_stores_no_device_directory() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "cli-dry").await;
    let stored = device.root.path().join(".library/directory.cbor");
    let before = std::fs::read(&stored).expect("the library stores its directory");
    let mut enrolled = device.library_device();
    enrolled.device_id = uuid::Uuid::now_v7();
    enrolled.dsk_public = capsule_core::crypto::keys::HybridSigningKey::generate().verifying_key();
    device
        .workspace
        .cross_sign_device(enrolled)
        .expect("another device joins");
    let published = device.publish_directory(&server).await;
    let (_home, db, store, remote) = cli(&server, &device).await;
    // The library as it was before it heard of the new device, once its lock is released.
    drop(device.workspace);
    std::fs::write(&stored, &before).expect("the earlier directory");
    let mut library = Workspace::open(device.root.path(), PASSPHRASE, FAST_KDF).expect("reopens");
    assert!(library.device_directory().core.directory_version < published);

    for dry_run in [true, false] {
        remote::sync(
            &remote,
            &store,
            &db,
            Some(&mut library),
            256,
            dry_run,
            false,
        )
        .await
        .expect("`capsule sync` completes");
        assert_eq!(
            library.device_directory().core.directory_version < published,
            dry_run,
            "dry run: {dry_run}"
        );
        assert_eq!(
            std::fs::read(&stored).expect("reads") == before,
            dry_run,
            "dry run: {dry_run}"
        );
    }
}
