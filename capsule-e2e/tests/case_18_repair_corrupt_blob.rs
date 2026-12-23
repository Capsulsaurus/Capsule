//! **E2E case 18**: bytes that rot on the server are uploaded again by a client that holds them
//! (issue #1370).
//!
//! Three things have to line up across the wire, and only the real server and the CLI's own
//! orchestration show that they do: the deep verdict condemns the blob before it answers, the
//! feed stops listing it, and an ordinary `capsule push`, which sends what the feed does not
//! list, seals the very same bytes again and is let in.

use capsule_cli::remote::{self, PushOptions, RemoteConfig};
use capsule_cli::session::SessionStore;
use capsule_cli::verify::VerifyOptions;
use capsule_e2e::fixtures::synthetic_jpeg;
use capsule_e2e::{Device, PROTOCOL_VERSION, Server};

#[tokio::test]
async fn e2e_case_18_a_push_repairs_a_blob_that_rotted_on_the_server() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "repair").await;
    let asset = device.import_file("kept.jpg", &synthetic_jpeg());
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
        protocol_version: PROTOCOL_VERSION.to_owned(),
    };
    let push = async |device: &mut Device| {
        let pushed = remote::push(
            &remote,
            &store,
            &mut device.workspace,
            PushOptions::default(),
        )
        .await
        .expect("the push completes");
        assert_eq!(pushed.verified_assets, 1, "{pushed:#?}");
        pushed.outcomes[0].uploaded
    };
    let options = VerifyOptions {
        deep: true,
        ..VerifyOptions::default()
    };
    push(&mut device).await;
    assert_eq!(push(&mut device).await, 0, "nothing is left to send");

    // Every bit of the original flips on the server's disk. Its address is its name.
    let original = device
        .workspace
        .asset(&asset)
        .expect("the asset")
        .chain
        .records()[0]
        .manifest
        .core
        .ciphertext_hash
        .to_hex();
    let path = server.blob_path(&original);
    let good = std::fs::read(&path).expect("the blob");
    let rotten: Vec<u8> = good.iter().map(|byte| !byte).collect();
    std::fs::write(&path, rotten).expect("damage");

    let summary = remote::verify_storage(&remote, &store, &device.workspace, &options)
        .await
        .expect("the verify runs");
    assert_eq!(summary.not_durable_assets, 1, "{summary:#?}");
    assert!(!path.exists(), "the damaged bytes are out of the store");

    assert_eq!(push(&mut device).await, 1, "the original, and nothing else");
    assert_eq!(std::fs::read(&path).expect("the blob is back"), good);
    let summary = remote::verify_storage(&remote, &store, &device.workspace, &options)
        .await
        .expect("the verify runs");
    assert_eq!(summary.durable_assets, 1, "{summary:#?}");
    assert_eq!(push(&mut device).await, 0, "the feed lists it again");
}
