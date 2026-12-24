//! The feed over the FFI: the state an app keeps is opaque and carries the anti-rewind rules, and
//! a re-announcement gives the server what its feed lost.

use std::sync::Mutex;

use super::*;

fn page(epoch: u64, seqs: &[u64], next: &str) -> MockResponse {
    let entries: Vec<_> = seqs
        .iter()
        .map(|seq| {
            serde_json::json!({
                "album_id": "album", "asset_id": format!("asset-{seq}"), "sync_seq": seq,
                "protocol_version": "2026-01-01", "change": "created", "manifest_cbor": "oA==",
                "blobs": [], "derivative_manifests": [], "original_held": true,
                "changed_at": "2026-01-01T00:00:00Z",
            })
        })
        .collect();
    let body = serde_json::json!({
        "entries": entries, "next_cursor": next, "has_more": false, "sync_epoch": epoch,
    });
    MockResponse::new(200, "OK").json_body(body.to_string())
}

/// A server whose feed answers `feed`, and that restores the first record of a re-announcement
/// and lacks the blobs of the rest.
async fn sync_server(feed: Arc<Mutex<MockResponse>>) -> MockServer {
    MockServer::start(move |request| match request.path.as_str() {
        "/v1/auth/login" => MockResponse::new(200, "OK").json_body(token_json()),
        "/v1/sync" => feed.lock().unwrap().clone(),
        "/v1/sync/reannounce" => {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let sent = body["manifests"].as_array().unwrap().len();
            let results: Vec<_> = (0..sent)
                .map(|at| match at {
                    0 => serde_json::json!({"outcome": "restored", "sync_seq": 1}),
                    _ => serde_json::json!({"outcome": "missing_blobs", "missing": ["aa"]}),
                })
                .collect();
            MockResponse::new(200, "OK")
                .json_body(serde_json::json!({ "results": results }).to_string())
        }
        _ => MockResponse::new(404, "Not Found").json_body(r#"{"error":"no route"}"#),
    })
    .await
}

#[tokio::test]
async fn ffi_sync_pull_keeps_the_floor_in_the_state_the_app_stores() {
    let feed = Arc::new(Mutex::new(page(1, &[1, 2], "c1")));
    let server = sync_server(feed.clone()).await;
    let session = login(&server).await;
    let pull = async |state: &[u8]| {
        session
            .sync_pull(server.base_url(), state.to_vec(), 10)
            .await
    };

    let first = pull(&[]).await.expect("the first page");
    assert_eq!((first.entries.len(), first.resyncing), (2, false));

    let refused = pull(&first.next_state).await;
    assert!(
        matches!(refused, Err(FfiError::Sync { .. })),
        "the same page again is a rewind"
    );
    let refused = pull(b"a server cursor").await;
    assert!(matches!(refused, Err(FfiError::InvalidArgument { .. })));

    // A page of a later epoch is not applied where it stands: the feed is read from its start.
    *feed.lock().unwrap() = page(2, &[1], "c2");
    let resynced = pull(&first.next_state).await.expect("the resync");
    assert!(resynced.resyncing);
}

/// A re-announcement is bulk work: on a path nobody reported, which counts as metered, it waits
/// and is listed, and on an unmetered one it goes.
#[tokio::test]
async fn ffi_reannounce_sends_what_the_feed_does_not_list() {
    let lib = tempfile::TempDir::new().unwrap();
    let workspace = enroll(lib.path());
    seal_assets(&workspace, 2);
    let server = sync_server(Arc::new(Mutex::new(page(1, &[], "c1")))).await;
    let session = login(&server).await;
    session
        .sync_reannounce(server.base_url(), workspace.clone())
        .await
        .expect_err("nothing is sent on a metered path");
    let waiting: Vec<_> = session.waiting_work().iter().map(|w| w.class).collect();
    assert_eq!(waiting, [FfiRequestClass::Reconciliation]);

    session.set_path(FfiPathSnapshot {
        cost: FfiPathCost::Unmetered,
        reachable: true,
        interface: FfiPathInterface::Wifi,
        power: FfiPowerState::External,
        thermal: FfiThermalState::Nominal,
        background_deadline_ms: None,
    });
    let report = session
        .sync_reannounce(server.base_url(), workspace)
        .await
        .expect("the re-announcement");
    assert_eq!(
        report,
        FfiReannounceReport {
            reannounced: 2,
            restored: 1,
            missing_blobs: 1,
            ..FfiReannounceReport::default()
        }
    );
    assert!(session.waiting_work().is_empty());
}
