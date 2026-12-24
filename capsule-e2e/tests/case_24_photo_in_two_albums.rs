//! **E2E case 24**: a photo put in a second album is pushed without sending its original again
//! (issue #1835).
//!
//! Only the real pair shows it: the entry's original is refused as held, the ladder resolves that
//! as a merge, and the server then publishes and accounts for two assets over one stored file.

use capsule_cli::album;
use capsule_cli::db::LocalDb;
use capsule_cli::remote::{self, PushOptions, RemoteConfig, TrashStatus};
use capsule_cli::session::SessionStore;
use capsule_cli::verify::VerifyOptions;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::{Device, Server};

#[tokio::test]
async fn e2e_case_24_a_photo_in_a_second_album_is_not_sent_again() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "albums").await;
    let asset = device.import_file("harbour.jpg", &synthetic_jpeg());
    let signed_in = device.login_again(&server).await;
    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let persisted = signed_in.export().await.expect("a live session exports");
    store.save(&persisted).expect("the session persists");
    let remote = RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    };
    let push = async |device: &mut Device| {
        remote::push(
            &remote,
            &store,
            &mut device.workspace,
            PushOptions::default(),
        )
        .await
        .expect("the push completes")
    };
    push(&mut device).await;

    let family = device.workspace.create_album("Family").expect("an album");
    let entry = device.workspace.add_to_album(&asset, family);
    let entry = entry.expect("the photo is put in it").asset_id;
    let pushed = push(&mut device).await;
    let sent = pushed
        .outcomes
        .iter()
        .find(|of| of.asset_id == entry.to_string());
    let sent = sent.expect("the entry is pushed");
    assert_eq!(sent.merged, 1, "the original, and nothing else: {sent:#?}");

    let summary = remote::verify_storage(
        &remote,
        &store,
        &device.workspace,
        &VerifyOptions::default(),
    )
    .await
    .expect("the verify runs");
    assert_eq!(summary.durable_assets, 2, "{summary:#?}");
    // Moved on to a third album, the photo leaves the second there and nothing is sent again.
    let trip = device.workspace.create_album("Trip").expect("an album");
    let moved = device.workspace.move_to_album(&entry, trip);
    let moved = moved.expect("the photo is moved").asset_id;
    let pushed = push(&mut device).await;
    let sent = pushed
        .outcomes
        .iter()
        .find(|of| of.asset_id == moved.to_string());
    assert_eq!(sent.expect("the entry is pushed").merged, 1);
    let departed = &pushed.held_records;
    assert_eq!(departed.len(), 1, "{departed:#?}");
    assert_eq!(departed[0].asset_id, entry.to_string());
    assert_eq!(departed[0].status, TrashStatus::Applied, "{departed:#?}");

    // The choice of where new photos go is the account's, and a sync brings it to a device.
    album::choose_default(&remote, &store, &device.workspace, trip)
        .await
        .expect("the album is chosen");
    device
        .workspace
        .keep_chosen_default_album(None)
        .expect("a device that has not heard");
    let db = tempfile::tempdir().expect("a temp dir");
    let db = LocalDb::open(&db.path().join("cli.sqlite"));
    let db = db.expect("a database");
    remote::sync(
        &remote,
        &store,
        &db,
        Some(&mut device.workspace),
        remote::DEFAULT_SYNC_PAGE_SIZE,
        false,
        false,
    )
    .await
    .expect("the sync completes");
    assert_eq!(device.workspace.chosen_default_album(), Some(trip));

    let again = push(&mut device).await;
    assert!(
        again.outcomes.iter().all(|of| of.uploaded == 0),
        "{again:#?}"
    );
}
