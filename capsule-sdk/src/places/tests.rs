use std::sync::Mutex;

use capsule_library::places::Languages;
use capsule_library::places::datasets::{Catalogue, Selection};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

use super::*;
use crate::testmock::{MockRequest, MockResponse, MockServer};

/// The bundled pack serves as every file here: a real one, which the store can open.
const FILE: &[u8] = placewise_world_admin::PACK;

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A release with one file, `world`, with the bytes of [`FILE`].
fn plan(store: &DatasetStore) -> Plan {
    let index = serde_json::json!({
        "schema": 3, "version": "2027.01", "mirrors": ["https://example.org/"], "sources": {},
        "packs": {"world": {
            "url": "world-2027.01.pw", "sha256": sha256(FILE), "size_bytes": FILE.len(),
            "kind": "base", "covers": ["*"], "languages": {"en": 1},
        }},
    });
    let selection = Selection {
        regions: Vec::new(),
        languages: Languages::new(["en"]).unwrap(),
    };
    let catalogue = Catalogue::parse(&index.to_string()).unwrap();
    catalogue.plan(&selection, store).unwrap()
}

fn store() -> (TempDir, DatasetStore) {
    let dir = TempDir::new().unwrap();
    let store = DatasetStore::new(dir.path().join("places"));
    (dir, store)
}

/// What a host that serves ranges answers.
fn ranged(request: &MockRequest, file: &[u8]) -> MockResponse {
    let range = request.header("range").unwrap().strip_prefix("bytes=");
    let (start, end) = range.unwrap().split_once('-').unwrap();
    let start: usize = start.parse().unwrap();
    let end = end.parse::<usize>().unwrap().min(file.len() - 1);
    let mut response = MockResponse::new(206, "Partial Content");
    response.body = file[start..=end].to_vec();
    response
}

async fn fetch(plan: &Plan, mirrors: &[String], store: &DatasetStore) -> Result<(), DatasetError> {
    let client = mirror_builder().build().unwrap();
    let class = ConnectionClass::Unmetered;
    fetch_with(&client, plan, mirrors, store, class, false, |_| {}).await
}

#[tokio::test]
async fn a_fetched_dataset_is_whole_and_in_use() {
    let (_dir, store) = store();
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/world-2027.01.pw");
        ranged(request, FILE)
    })
    .await;
    let seen = Mutex::new(Vec::new());
    let client = mirror_builder().build().unwrap();
    let class = ConnectionClass::Unmetered;
    fetch_with(
        &client,
        &plan(&store),
        &[server.base_url()],
        &store,
        class,
        false,
        |p| seen.lock().unwrap().push((p.received, p.total)),
    )
    .await
    .unwrap();

    let total = FILE.len() as u64;
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.first(), Some(&(0, total)));
    assert_eq!(seen.last(), Some(&(total, total)));
    assert!(seen.is_sorted());
    let plan = plan(&store);
    assert!(plan.missing.is_empty(), "{plan:?}");
    assert_eq!(store.in_use().unwrap(), [store.path(&plan.held[0])]);
}

/// N8: a mirror learns the file and the address it was asked from, and nothing else.
#[tokio::test]
async fn a_mirror_is_told_nothing_about_the_user() {
    let (_dir, store) = store();
    let headers = std::sync::Arc::new(Mutex::new(Vec::new()));
    let heard = headers.clone();
    let server = MockServer::start(move |request| {
        let mut heard = heard.lock().unwrap();
        heard.extend(request.headers.iter().map(|(k, _)| k.to_ascii_lowercase()));
        ranged(request, FILE)
    })
    .await;
    fetch(&plan(&store), &[server.base_url()], &store)
        .await
        .unwrap();
    let mut headers = headers.lock().unwrap().clone();
    headers.sort();
    headers.dedup();
    assert_eq!(headers, ["accept", "host", "range"]);
}

#[tokio::test]
async fn the_next_mirror_is_tried_when_one_is_down_wrong_or_missing_the_file() {
    let wrong = MockServer::start(|request| ranged(request, &vec![7; FILE.len()])).await;
    let absent = MockServer::start(|_| MockResponse::new(404, "Not Found")).await;
    let broken = MockServer::start(|_| MockResponse::new(503, "Unavailable")).await;
    let good = MockServer::start(|request| ranged(request, FILE)).await;
    let closed = "http://127.0.0.1:9".to_owned();
    for bad in [
        wrong.base_url(),
        absent.base_url(),
        broken.base_url(),
        closed,
    ] {
        let (_dir, store) = store();
        fetch(&plan(&store), &[bad, good.base_url()], &store)
            .await
            .unwrap();
        assert!(plan(&store).missing.is_empty());
    }
}

/// The bytes a stopped fetch left are not asked for again, even from another mirror.
#[tokio::test]
async fn a_fetch_goes_on_where_the_last_one_stopped() {
    let (_dir, store) = store();
    let first = plan(&store);
    let held = 1_000_000;
    std::fs::create_dir_all(store.root()).unwrap();
    let partial = crate::fetch::partial_path(&store.path(&first.missing[0]));
    std::fs::write(&partial, &FILE[..held]).unwrap();
    assert_eq!(store.in_use().unwrap(), Vec::<std::path::PathBuf>::new());
    let server = MockServer::start(move |request| {
        let range = request.header("range").unwrap();
        assert!(!range.starts_with("bytes=0-"), "{range}");
        ranged(request, FILE)
    })
    .await;
    fetch(&first, &[server.base_url()], &store).await.unwrap();
    assert!(plan(&store).missing.is_empty());
}

#[tokio::test]
async fn wrong_bytes_are_never_put_in_place() {
    let (_dir, store) = store();
    let server = MockServer::start(|request| ranged(request, &vec![7; FILE.len()])).await;
    let error = fetch(&plan(&store), &[server.base_url()], &store)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            DatasetError::Unavailable {
                last: FetchError::IntegrityFailed { .. },
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(store.in_use().unwrap(), Vec::<std::path::PathBuf>::new());
}

/// A host without ranges would send the whole file for every window.
#[tokio::test]
async fn a_host_that_ignores_ranges_is_not_asked_twice() {
    let (_dir, store) = store();
    let requests = std::sync::Arc::new(Mutex::new(0));
    let counted = requests.clone();
    let server = MockServer::start(move |_| {
        *counted.lock().unwrap() += 1;
        let mut response = MockResponse::new(200, "OK");
        response.body = FILE.to_vec();
        response
    })
    .await;
    let outcome = fetch(&plan(&store), &[server.base_url()], &store).await;
    let windows = FILE.len() as u64 / crate::fetch::SINK_WINDOW + 1;
    if windows == 1 {
        outcome.unwrap();
        assert_eq!(*requests.lock().unwrap(), 1);
    } else {
        assert!(matches!(outcome, Err(DatasetError::Unavailable { .. })));
        assert_eq!(*requests.lock().unwrap(), 2);
    }
}

#[tokio::test]
async fn a_metered_connection_waits_for_the_user() {
    let (_dir, store) = store();
    let server = MockServer::start(|request| ranged(request, FILE)).await;
    let client = mirror_builder().build().unwrap();
    let plan = plan(&store);
    let mirrors = [server.base_url()];
    let go =
        |class, confirmed| fetch_with(&client, &plan, &mirrors, &store, class, confirmed, |_| {});
    for class in [ConnectionClass::Metered, ConnectionClass::Constrained] {
        let refused = go(class, false).await;
        assert!(matches!(
            refused,
            Err(DatasetError::Metered { bytes }) if bytes == FILE.len() as u64
        ));
    }
    let offline = go(ConnectionClass::Offline, true).await;
    assert!(matches!(offline, Err(DatasetError::Offline)));
    assert!(!store.root().exists(), "a refusal touches nothing");
    go(ConnectionClass::Metered, true).await.unwrap();
}

#[tokio::test]
async fn two_fetches_do_not_write_one_file() {
    let (_dir, store) = store();
    std::fs::create_dir_all(store.root()).unwrap();
    let lock = File::create(store.root().join(LOCK)).unwrap();
    lock.lock().unwrap();
    let error = fetch(&plan(&store), &["http://127.0.0.1:9".to_owned()], &store).await;
    assert!(matches!(error, Err(DatasetError::Busy)), "{error:?}");
}

/// The production client refuses a mirror that is not https.
#[tokio::test]
async fn a_plain_http_mirror_is_refused() {
    let (_dir, store) = store();
    let server = MockServer::start(|_| panic!("asked without TLS")).await;
    let mirrors = [server.base_url(), server.base_url()];
    let class = ConnectionClass::Unmetered;
    let plan = plan(&store);
    // The last mirror is retried for minutes; one paused clock makes that instant.
    tokio::time::pause();
    let outcome = fetch_datasets(&plan, &mirrors, &store, class, false, |_| {}).await;
    assert!(outcome.is_err());
}
