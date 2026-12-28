//! Opening a library beside a sync store.

use capsule_core::sidecar::CullFlag;

use super::*;
use crate::testing::{PASSPHRASE, Scratch};

fn opener(sync_store: Option<PathBuf>) -> Opener<'static> {
    Opener {
        client_id: "capsule-test",
        client_version: "1.2.3",
        sync_store,
    }
}

/// A sync store that holds `asset` from a newer version.
fn store(path: &Path, asset: Uuid) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE synced_held (asset_id TEXT, newer INTEGER)")
        .unwrap();
    let id = base64::engine::general_purpose::STANDARD.encode(asset.as_bytes());
    conn.execute("INSERT INTO synced_held VALUES (?1, 1)", [id])
        .unwrap();
}

#[test]
fn an_asset_of_a_newer_version_opens_and_refuses_an_edit() {
    let scratch = Scratch::new();
    let (ws, photos) = scratch.with_photos(2);
    drop(ws);
    let sync_store = scratch.path("sync.sqlite");
    store(&sync_store, photos[0]);

    let mut ws = opener(Some(sync_store))
        .open(&scratch.library(), PASSPHRASE)
        .unwrap();
    let refused = ws.set_cull(&photos[0], CullFlag::Pick);
    assert!(refused.is_err(), "the edit would fork it");
    ws.set_cull(&photos[1], CullFlag::Pick).unwrap();
    let chain = &ws.asset(&photos[1]).unwrap().chain;
    let author = &chain.records().last().unwrap().manifest.core.client_version;
    assert!(author.starts_with("capsule-test/1.2.3"), "{author}");
}

#[test]
fn a_store_that_is_missing_or_broken_holds_nothing_back() {
    let scratch = Scratch::new();
    drop(scratch.create());
    let broken = scratch.path("broken.sqlite");
    std::fs::write(&broken, "no database").unwrap();
    for sync_store in [None, Some(scratch.path("none.sqlite")), Some(broken)] {
        let ws = opener(sync_store).open(&scratch.library(), PASSPHRASE);
        assert!(ws.unwrap().newer_assets().is_empty());
    }
}

#[test]
fn a_wrong_passphrase_is_told_as_the_library_tells_it() {
    let scratch = Scratch::new();
    drop(scratch.create());
    let refused = opener(None).open(&scratch.library(), "wrong");
    assert!(matches!(refused, Err(OpenError::Library(_))));
}
