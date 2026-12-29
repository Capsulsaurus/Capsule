//! **E2E case 23** — `capsule import --stream` against the real server: an import that keeps no
//! local original.
//!
//! The library's own tests drive the window over scripted servers. This one drives what the CLI
//! ships, over the real composition root: each file is imported, pushed, confirmed under a
//! verified receipt and a fresh verdict, and only then released.

use std::path::Path;

use capsule_cli::import_stream::{StreamFileStatus, StreamImportReport, StreamRun, stream_import};
use capsule_cli::remote::{self, PushOptions, RemoteConfig};
use capsule_cli::restore::{RESTORE_RANGE_WINDOW, RestoreOptions, RestoreScope};
use capsule_cli::session::SessionStore;
use capsule_core::domain::ImportMode;
use capsule_e2e::{Device, Server};
use capsule_library::import::{
    CancellationToken, ImportConfig, SourceMetadataIndex, plan, scan_paths,
};
use capsule_library::lifecycle::Workspace;
use capsule_sdk::net::ConnectionClass;

fn remote_for(server: &Server) -> RemoteConfig {
    RemoteConfig {
        auth_endpoint: server.auth_base(),
        sync_endpoint: server.base_url().to_owned(),
        upload_endpoint: server.upload_base(),
        albums_endpoint: server.albums_base(),
    }
}

async fn stream(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    source: &Path,
) -> Result<StreamImportReport, capsule_cli::import_stream::StreamImportError> {
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..ImportConfig::default()
    };
    let scanned = scan_paths(&[source.to_path_buf()]).expect("the source scans");
    let planned = plan(&scanned, workspace.db(), &config).expect("the source plans");
    let run = StreamRun {
        plan: &planned,
        config: &config,
        source: &SourceMetadataIndex::empty(),
        options: PushOptions::default(),
        cancel: &CancellationToken::new(),
    };
    stream_import(remote, store, workspace, run, |_| {}).await
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_case_23_a_streaming_import_keeps_no_local_original_and_loses_none() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "streaming-import").await;
    let source = device.staging.path().join("card");
    std::fs::create_dir_all(&source).expect("the source directory");
    let files = [
        // A stack: both members go through the window.
        ("IMG_1.JPG", b"the jpeg of a pair".to_vec()),
        ("IMG_1.ARW", b"the raw of a pair".to_vec()),
        ("clip.mp4", vec![7u8; 300_000]),
    ];
    for (name, contents) in &files {
        std::fs::write(source.join(name), contents).expect("the source file writes");
    }

    // Without a server nothing is imported: the run asks it before it admits a file.
    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let remote = remote_for(&server);
    assert!(
        stream(&remote, &store, &mut device.workspace, &source)
            .await
            .is_err(),
        "no session is stored"
    );
    assert!(device.workspace.asset_ids().is_empty());

    let signed_in = device.login_again(&server).await;
    store
        .save(&signed_in.export().await.expect("a live session exports"))
        .expect("the session persists");
    let report = stream(&remote, &store, &mut device.workspace, &source)
        .await
        .expect("the window runs");

    assert_eq!(report.released, files.len(), "{report:#?}");
    assert_eq!((report.retained, report.errors), (0, 0), "{report:#?}");
    assert!(report.paused.is_none());
    assert!(
        report
            .outcomes
            .iter()
            .all(|o| o.status == StreamFileStatus::Released)
    );
    let ids = device.workspace.asset_ids();
    assert_eq!(ids.len(), files.len());
    assert_eq!(
        device.workspace.assets_without_original(),
        ids,
        "every local original was released"
    );
    for (name, _) in &files {
        assert!(!source.join(name).exists(), "{name}: Move released it");
    }
    assert_eq!(
        device
            .workspace
            .db()
            .query_timeline(0, 10)
            .expect("the timeline reads")
            .len(),
        2,
        "the pair is one stack"
    );

    // What was released is still the user's: every original comes back byte for byte.
    let out = tempfile::tempdir().expect("a restore directory");
    let options = RestoreOptions {
        scope: RestoreScope::Library,
        out: out.path().to_path_buf(),
        connection: ConnectionClass::Unmetered,
        range_window: RESTORE_RANGE_WINDOW,
    };
    let restored = remote::restore(&remote, &store, &device.workspace, &options)
        .await
        .expect("the restore runs");
    let mut back: Vec<Vec<u8>> = restored
        .outcomes
        .iter()
        .map(|o| std::fs::read(o.path.as_ref().expect("a path")).expect("it reads"))
        .collect();
    let mut sent: Vec<Vec<u8>> = files.iter().map(|(_, c)| c.clone()).collect();
    back.sort();
    sent.sort();
    assert!(back == sent, "every original restores byte for byte");
}

/// A run that lost the server keeps the file it was at. The same command goes on: it uploads and
/// releases that one, though its plan now calls the source a duplicate, and imports the rest.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_case_23_a_paused_streaming_import_releases_what_it_kept() {
    let server = Server::boot().await;
    let mut device = Device::register(&server, "streaming-paused").await;
    let source = device.staging.path().join("card");
    std::fs::create_dir_all(&source).expect("the source directory");
    for name in ["a.jpg", "b.jpg"] {
        std::fs::write(source.join(name), name).expect("the source file writes");
    }
    let home = tempfile::tempdir().expect("a temp CLI home");
    let store = SessionStore::new(home.path().join("session.json"));
    let signed_in = device.login_again(&server).await;
    store
        .save(&signed_in.export().await.expect("a live session exports"))
        .expect("the session persists");

    // Nothing listens where the uploads go.
    let cut = RemoteConfig {
        upload_endpoint: "http://127.0.0.1:9/v1/upload".to_owned(),
        ..remote_for(&server)
    };
    let paused = stream(&cut, &store, &mut device.workspace, &source)
        .await
        .expect("a pause is a report");
    assert!(paused.paused.is_some(), "{paused:#?}");
    assert_eq!((paused.released, paused.retained), (0, 1), "{paused:#?}");
    let kept = device.workspace.asset_ids();
    assert_eq!(kept.len(), 1);
    assert!(device.workspace.has_original(&kept[0]));

    let resumed = stream(&remote_for(&server), &store, &mut device.workspace, &source)
        .await
        .expect("the run goes on");
    assert_eq!(resumed.released_earlier, 1, "{resumed:#?}");
    assert_eq!(resumed.kept_earlier, 0, "{resumed:#?}");
    assert_eq!(
        (resumed.released, resumed.duplicates),
        (1, 1),
        "{resumed:#?}"
    );
    assert!(resumed.paused.is_none());
    assert_eq!(
        device.workspace.assets_without_original(),
        device.workspace.asset_ids(),
        "no original is left on the device"
    );
}
