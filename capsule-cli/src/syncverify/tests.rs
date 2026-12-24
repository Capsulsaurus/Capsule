use super::*;

/// An epoch this device does not know may be one another device opened, so its asset waits for the
/// key. A signature that does not verify is refused.
#[test]
fn an_epoch_not_known_here_waits_and_a_bad_signature_does_not() {
    let hold = |reason| hold_of(&QuarantineReason::Rejected(reason));
    let newer = hold(RejectReason::WrongEpoch);
    assert_eq!(newer.state, HoldState::Pending);
    assert!(newer.waits_for_a_key());
    let forged = hold(RejectReason::BadWriteSig);
    assert_eq!(forged.state, HoldState::Quarantined);
    assert!(!forged.waits_for_a_key());
}

/// Judged from the head before it, a checkpoint would go unchecked for who signed it. So the whole
/// chain is judged, whether the verified head is still served or is one the checkpoint stands for,
/// and a chain without that head stays stale.
#[test]
fn a_checkpoint_after_the_verified_head_is_judged_from_the_create() {
    let (lib, src) = (
        tempfile::TempDir::new().unwrap(),
        tempfile::TempDir::new().unwrap(),
    );
    let fast = capsule_core::crypto::primitives::Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(lib.path(), b"pw", fast).unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Default").unwrap();
    let photo = src.path().join("photo.jpg");
    std::fs::write(&photo, b"a photo").unwrap();
    let opts = capsule_library::lifecycle::SignedImportOptions {
        move_source: false,
        defer_source_release: false,
        stack: None,
        enrichment: None,
    };
    let asset = ws.import_asset_with(album, &photo, &opts).unwrap().asset_id;
    for n in 0..67 {
        ws.set_caption(&asset, &n.to_string()).unwrap();
    }
    let chain = ws.asset(&asset).unwrap().chain.records().to_vec();
    let bytes = |record| capsule_core::cbor::to_canonical_vec(record).unwrap();
    let kept: Vec<Vec<u8>> = chain
        .iter()
        .filter(|record| !record.is_replaceable())
        .chain(chain.last())
        .map(bytes)
        .collect();
    assert_eq!(
        kept.len(),
        3,
        "the create, the checkpoint and one more edit"
    );

    for held in [&chain[0], &chain[1], &chain[65]] {
        let (records, from) = after_verified(kept.clone(), Some(VerifiedHead::of(held))).unwrap();
        assert_eq!((records.len(), from), (3, None));
        ws.verify_remote_chain(album, &records, None, from)
            .unwrap()
            .unwrap();
    }
    let checkpoint = VerifiedHead::of(&chain[66]);
    let (records, from) = after_verified(kept.clone(), Some(checkpoint)).unwrap();
    assert_eq!((records.len(), from), (1, Some(checkpoint)));
    // The library itself refuses one it is handed after a verified head.
    assert!(
        ws.verify_remote_chain(album, &kept[1..], None, Some(VerifiedHead::of(&chain[0])))
            .unwrap()
            .is_err()
    );
    let stranger = VerifiedHead {
        record: hash_bytes(b"elsewhere"),
        wrapped_key: None,
    };
    let stale = after_verified(kept, Some(stranger)).unwrap_err();
    assert_eq!(stale.reason, "stale");
}
