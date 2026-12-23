use tempfile::TempDir;

use super::*;
use crate::library::{BlobVerdict, DeepResult, RetainReason, StorageVerdict, VerifierError};
use crate::lifecycle::{FAST_PARAMS, fast_workspace};

/// A server that holds every blob it is asked about, or none.
struct Server {
    holds: bool,
}

impl StorageVerifier for Server {
    fn verify(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> std::result::Result<StorageVerdict, VerifierError> {
        Ok(StorageVerdict {
            asset_id,
            durable: self.holds,
            blobs: blob_hashes
                .iter()
                .map(|hash| BlobVerdict {
                    hash: *hash,
                    role: crate::library::BlobRole::Original,
                    stored: self.holds,
                    indexed: self.holds,
                    retrievable: self.holds,
                    deep: Some(DeepResult::Intact),
                })
                .collect(),
            checked_at: "2026-10-22T00:00:00Z".into(),
        })
    }

    fn receipt_verified(&self, _: Uuid, _: &[Hash32]) -> std::result::Result<bool, VerifierError> {
        Ok(self.holds)
    }
}

fn one_asset(lib: &TempDir) -> (Workspace, Uuid) {
    let src = TempDir::new().unwrap();
    let img = src.path().join("photo.jpg");
    fs::write(&img, b"\xFF\xD8\xFF before the edit").unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let id = ws.import_asset(album, &img).unwrap();
    (ws, id)
}

/// A displaced original outlives its replacement until the server holds the asset, whatever is
/// written over its name.
#[test]
fn a_displaced_original_is_held_until_the_gate_passes() {
    let lib = TempDir::new().unwrap();
    let (ws, id) = one_asset(&lib);
    let before = ws.read_plaintext(&id).unwrap();
    let held = ws
        .hold_superseded(ws.asset(&id).unwrap())
        .unwrap()
        .expect("the original is here");
    // The replacement is staged beside the original and renamed over it.
    let staged = lib.path().join("replacement");
    fs::write(&staged, b"\xFF\xD8\xFF after").unwrap();
    fs::rename(&staged, ws.original_path(&id).unwrap()).unwrap();
    ws.settle_replaced(&held, false).unwrap();
    assert_eq!(fs::read(&held.path).unwrap(), before);

    assert_eq!(
        ws.release_superseded(&Server { holds: false }, id).unwrap(),
        ReleaseDecision::Retain(RetainReason::NotDurable)
    );
    assert_eq!(ws.superseded_originals(), vec![held]);

    // The asset must verify here too, so give it back the original its record signs.
    fs::write(ws.original_path(&id).unwrap(), &before).unwrap();
    assert!(
        ws.release_superseded(&Server { holds: true }, id)
            .unwrap()
            .is_release()
    );
    assert!(ws.superseded_originals().is_empty());
}

/// A crash after the new original took the name and before the record that signs it landed: the
/// next open puts the old one back, and the asset verifies.
#[test]
fn an_unfinished_replacement_is_undone_on_open() {
    let lib = TempDir::new().unwrap();
    let id = {
        let (ws, id) = one_asset(&lib);
        ws.hold_superseded(ws.asset(&id).unwrap()).unwrap();
        let original = ws.original_path(&id).unwrap();
        let staged = lib.path().join("replacement");
        fs::write(&staged, b"\xFF\xD8\xFF after").unwrap();
        fs::rename(&staged, &original).unwrap();
        id
    };
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(
        ws.read_plaintext(&id).unwrap(),
        b"\xFF\xD8\xFF before the edit"
    );
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    assert!(ws.superseded_originals().is_empty());
}

/// A copy the server gave this device is not held once the replacement is written, and a purge
/// leaves none.
#[test]
fn a_fetched_original_is_not_held_and_a_purge_removes_the_rest() {
    let lib = TempDir::new().unwrap();
    let (mut ws, id) = one_asset(&lib);
    let held = ws.hold_superseded(ws.asset(&id).unwrap()).unwrap().unwrap();
    ws.settle_replaced(&held, true).unwrap();
    assert!(ws.superseded_originals().is_empty());

    ws.hold_superseded(ws.asset(&id).unwrap()).unwrap();
    ws.soft_delete(&id, 30).unwrap();
    ws.purge(&id).unwrap();
    assert!(ws.superseded_originals().is_empty());
}
