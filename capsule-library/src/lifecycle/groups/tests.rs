use tempfile::TempDir;

use super::super::fast_workspace;
use super::*;

// ── Aggregated federated albums ──────────────────────────────────────

/// The op-path write half is **server-opaque**: the sealed group-assertion operation the
/// server would store carries no plaintext group facts — they live only inside the AMK
/// AEAD. A member re-derives the AMK and opens it; a non-member cannot.
#[test]
fn album_group_assertion_op_is_amk_sealed_and_opaque() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Alice trip").unwrap();

    let invite = ws
        .create_album_group(album, "Summer-Roadtrip-Secret", "alice.tld")
        .unwrap();
    let wire = ws.seal_album_group_op(&album).unwrap();

    // The server-stored ciphertext never exposes the group id or name in the clear.
    let gid_bytes = invite.group_id.as_bytes();
    assert!(
        !wire.windows(gid_bytes.len()).any(|w| w == gid_bytes),
        "group_id must not appear in the sealed op"
    );
    assert!(
        !wire
            .windows(b"Summer-Roadtrip-Secret".len())
            .any(|w| w == b"Summer-Roadtrip-Secret"),
        "group name must not appear in the sealed op"
    );

    // A member (holds the AMK) re-opens it to the exact reconciled assertion.
    let opened = ws
        .open_album_group_op(&album, &wire, &ws.user_id())
        .unwrap();
    assert_eq!(opened.group_id, invite.group_id);
    assert_eq!(opened.name(), Some("Summer-Roadtrip-Secret"));
    assert!(opened.verify(&album, ws.device_directory()));

    // A non-member workspace (different account → different album keys) cannot open it: it
    // does not even hold the album, which is exactly why a stranger can never inject.
    let lib2 = TempDir::new().unwrap();
    let ws2 = fast_workspace(lib2.path());
    assert!(
        ws2.open_album_group_op(&album, &wire, &ws.user_id())
            .is_err()
    );
}

/// End-to-end composition + injection-refusal + partial-view + leave through the workspace:
/// two constituents assert the same group and compose into one capture-time-ordered view; a
/// third member album that never asserts the group is refused; an unreachable origin degrades
/// visibly without removal; leaving removes the assertion so the constituent drops out.
#[test]
fn album_group_view_composes_refuses_degrades_and_leaves() {
    let alice_lib = TempDir::new().unwrap();
    let bob_lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let img = src.path().join("p.jpg");
    std::fs::write(&img, b"\xFF\xD8\xFF group photo").unwrap();

    // Alice creates the group on her constituent and imports one asset.
    let mut alice = fast_workspace(alice_lib.path());
    let a_album = alice.create_album("Alice").unwrap();
    let a_other = alice.create_album("Alice-unrelated").unwrap(); // a member album NOT in the group.
    alice.import_asset(a_album, &img).unwrap();
    alice.import_asset(a_other, &img).unwrap();
    let invite = alice
        .create_album_group(a_album, "Trip", "alice.tld")
        .unwrap();

    // Bob joins the group on his own constituent (the invite rides as data) and imports.
    let mut bob = fast_workspace(bob_lib.path());
    let b_album = bob.create_album("Bob").unwrap();
    bob.import_asset(b_album, &img).unwrap();
    bob.join_album_group(b_album, &invite, "bob.tld").unwrap();

    // Alice reads Bob's assertion off the feed and folds it in (LWW name + hint union), once she
    // holds his devices.
    let bob_assertion = bob.album_group_assertion(&b_album).unwrap().clone();
    let bob_id = bob.user_id();
    assert!(matches!(
        alice.merge_album_group_assertion(b_album, &bob_assertion, &bob_id),
        Err(LifecycleError::UnknownAuthor(unknown)) if unknown == bob_id
    ));
    alice
        .trust_author(bob_id, &bob.user_ik_public(), bob.device_directory())
        .unwrap();
    assert!(
        alice
            .merge_album_group_assertion(b_album, &bob_assertion, &bob_id)
            .unwrap()
    );

    // Alice renders the aggregate over her constituents + Bob's (a remote constituent she is
    // a member of). Bob's origin is momentarily unreachable → partial view.
    let a_c = alice.local_constituent(a_album, "alice.tld", true, false);
    let a_other_c = alice.local_constituent(a_other, "alice.tld", true, false); // no assertion.
    let bob_remote = capsule_core::federation::Constituent {
        album_id: b_album,
        contributor: bob_id,
        home_server: "bob.tld".into(),
        is_member: true, // Alice holds Bob's AMK via the album invite.
        assertion: Some(bob_assertion),
        reachable: false, // bob.tld is down.
        blocked: false,
        assets: vec![capsule_core::federation::AggregateAsset {
            asset_id: bob.asset_ids()[0],
            capture_timestamp: 10,
        }],
    };
    let view = capsule_core::federation::render_aggregate(
        invite.group_id,
        invite.creator,
        &[a_c, a_other_c, bob_remote],
        None,
    );

    // Composition: Alice's group asset + Bob's asset; the unrelated album is refused.
    assert_eq!(
        view.entries.len(),
        2,
        "only the two group constituents compose"
    );
    assert!(view.entries.iter().any(|e| e.home_server == "alice.tld"));
    assert!(view.entries.iter().any(|e| e.home_server == "bob.tld"));
    // Partial view: Bob's origin is degraded but not removed.
    assert!(view.partial);
    assert!(
        view.entries
            .iter()
            .find(|e| e.home_server == "bob.tld")
            .unwrap()
            .degraded
    );
    // Alice created the group, so the name is hers.
    assert_eq!(view.group_name.as_deref(), Some("Trip"));

    // Leave: Alice removes her assertion → her constituent no longer admits into the group.
    assert!(alice.leave_album_group(a_album, None).unwrap());
    assert!(alice.album_group_assertion(&a_album).is_none());
    let a_c_after = alice.local_constituent(a_album, "alice.tld", true, false);
    assert!(
        !a_c_after.admits(invite.group_id),
        "a constituent with no assertion drops out of the group"
    );
}

/// The AEAD separates the document kinds sealed under one album's AMK: a group assertion does not
/// open as the album's label record, as a stack's, or as a metadata blob.
#[test]
fn a_group_assertion_opens_only_as_a_group_assertion() {
    use capsule_core::crypto::encryption::{blob_nonce, open_blob, open_document};
    use capsule_core::crypto::keys::{Amk, DocKind};
    use capsule_core::sidecar::{ALBUM_DOC_SCHEMA_V1, AlbumDocV1, DocError};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    ws.create_album_group(album, "G", "a.tld").unwrap();
    let wire = ws.seal_album_group_op(&album).unwrap();
    let keys = ws.album(&album).unwrap();
    let amk = Amk::from_bytes(keys.amks[&keys.current_epoch]);

    let err = AlbumDocV1::open_sealed(&wire, &amk, &album, ALBUM_DOC_SCHEMA_V1).unwrap_err();
    assert!(matches!(err, DocError::Crypto(_)), "{err:?}");
    assert!(open_document(&amk, DocKind::Stack, &album, &wire).is_err());
    let blob_key = amk.derive_blob_key(&album, &blob_nonce(&wire).unwrap());
    assert!(open_blob(&blob_key, &wire).is_err());
    assert!(open_document(&amk, DocKind::GroupAssertion, &album, &wire).is_ok());
}

/// A received group operation is opened only when the album's writer signed it.
#[test]
fn a_group_operation_must_be_signed_by_the_albums_writer() {
    use capsule_core::cbor;
    use capsule_core::crypto::encryption::seal_document;
    use capsule_core::crypto::keys::{Amk, DocKind, HybridSigningKey};

    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    ws.create_album_group(album, "G", "a.tld").unwrap();
    let keys = ws.album(&album).unwrap();
    let amk = Amk::from_bytes(keys.amks[&keys.current_epoch]);
    let author = ws.user_id();

    let signed = ws.album_group_assertion(&album).unwrap().clone();
    let mut unsigned = signed.clone();
    unsigned.unsign();
    let mut by_another = signed.clone();
    by_another
        .sign(&album, ws.author(), &HybridSigningKey::generate())
        .unwrap();
    let mut by_identity = signed.clone();
    by_identity
        .sign(&album, ws.author(), &ws.account.user_ik)
        .unwrap();
    let mut altered = signed.clone();
    altered.group_id = uuid::Uuid::now_v7();
    for (assertion, accepted) in [
        (signed, true),
        (unsigned, false),
        (by_another, false),
        (by_identity, false),
        (altered, false),
    ] {
        let plaintext = cbor::to_canonical_vec(&assertion).unwrap();
        let wire = seal_document(
            &amk,
            AmkVersion(1),
            DocKind::GroupAssertion,
            &album,
            &plaintext,
        )
        .unwrap();
        assert_eq!(
            ws.open_album_group_op(&album, &wire, &author).is_ok(),
            accepted
        );
    }
}

/// A merge takes only an assertion its album's writer signed, whether or not one is already held.
#[test]
fn a_merge_refuses_an_assertion_its_writer_did_not_sign() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let mut bob = fast_workspace(bob_lib.path());
    let b_album = bob.create_album("Bob").unwrap();
    bob.create_album_group(b_album, "Trip", "bob.tld").unwrap();
    let signed = bob.album_group_assertion(&b_album).unwrap().clone();
    let mut unsigned = signed.clone();
    unsigned.unsign();

    let (bob_id, alice_id) = (bob.user_id(), alice.user_id());
    alice
        .trust_author(bob_id, &bob.user_ik_public(), bob.device_directory())
        .unwrap();
    assert!(
        alice
            .merge_album_group_assertion(b_album, &unsigned, &bob_id)
            .is_err()
    );
    assert!(
        alice
            .merge_album_group_assertion(b_album, &signed, &alice_id)
            .is_err()
    );
    assert!(
        alice.album_group_assertion(&b_album).is_none(),
        "nothing merged"
    );

    assert!(
        alice
            .merge_album_group_assertion(b_album, &signed, &bob_id)
            .unwrap()
    );
    assert!(
        alice
            .merge_album_group_assertion(b_album, &unsigned, &bob_id)
            .is_err()
    );
    assert_eq!(alice.album_group_assertion(&b_album), Some(&signed));
}

/// A merge that makes a new version signs it, so it opens elsewhere. Only an assertion signed for
/// the same album merges.
#[test]
fn a_merged_assertion_is_signed_and_opens() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let other = ws.create_album("B").unwrap();
    ws.create_album_group(album, "Trip", "a.tld").unwrap();
    let author = ws.user_id();

    // Another device renames the first version while this one does.
    let mut later = ws.album_group_assertion(&album).unwrap().clone();
    later
        .rename("Voyage", "2026-01-01T00:00:00Z", uuid::Uuid::max())
        .unwrap();
    later.sign(&other, ws.author(), ws.device_signer()).unwrap();
    assert!(
        ws.merge_album_group_assertion(album, &later, &author)
            .is_err()
    );
    later.sign(&album, ws.author(), ws.device_signer()).unwrap();
    ws.rename_album_group(album, "Journey").unwrap();
    assert!(
        ws.merge_album_group_assertion(album, &later, &author)
            .unwrap()
    );
    let wire = ws.seal_album_group_op(&album).unwrap();
    let opened = ws.open_album_group_op(&album, &wire, &author).unwrap();
    assert_eq!(opened.name(), Some("Voyage"), "the larger device");
    assert_eq!(opened.group_name.superseded[0].value, "Journey");
    assert_eq!(opened.version, 3);
}

/// Only the account that created a group names it.
#[test]
fn a_contributor_does_not_rename_the_group() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let mut bob = fast_workspace(bob_lib.path());
    let a_album = alice.create_album("Alice").unwrap();
    let b_album = bob.create_album("Bob").unwrap();
    let invite = alice.create_album_group(a_album, "Trip", "a.tld").unwrap();
    bob.join_album_group(b_album, &invite, "b.tld").unwrap();

    let before = bob.album_group_assertion(&b_album).unwrap().clone();
    assert!(matches!(
        bob.rename_album_group(b_album, "Bob's"),
        Err(LifecycleError::NotGroupCreator(group)) if group == invite.group_id
    ));
    assert_eq!(bob.album_group_assertion(&b_album), Some(&before));
    alice.rename_album_group(a_album, "Lisbon").unwrap();

    let view = capsule_core::federation::render_aggregate(
        invite.group_id,
        invite.creator,
        &[
            bob.local_constituent(b_album, "b.tld", true, false),
            alice.local_constituent(a_album, "a.tld", true, false),
        ],
        None,
    );
    assert_eq!(view.group_name.as_deref(), Some("Lisbon"));
}

/// An assertion that was removed when its album left the group does not come back when the version
/// verified before is handed over again.
#[test]
fn a_replayed_assertion_does_not_undo_leaving() {
    let lib = TempDir::new().unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    ws.create_album_group(album, "Trip", "a.tld").unwrap();
    let author = ws.user_id();
    let first = ws.album_group_assertion(&album).unwrap().clone();
    ws.rename_album_group(album, "Lisbon").unwrap();
    assert!(
        !ws.merge_album_group_assertion(album, &first, &author)
            .unwrap(),
        "older than the held one"
    );
    let second = ws.album_group_assertion(&album).unwrap().clone();
    assert_eq!(second.name(), Some("Lisbon"));

    assert!(ws.leave_album_group(album, None).unwrap());
    for old in [&first, &second] {
        assert!(!ws.merge_album_group_assertion(album, old, &author).unwrap());
    }
    assert!(ws.album_group_assertion(&album).is_none());
}

/// Whoever holds the keys of an ended account signs what they like. What came before stays.
#[test]
fn an_ended_account_adds_nothing_to_a_group() {
    let (alice_lib, bob_lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut alice = fast_workspace(alice_lib.path());
    let mut bob = fast_workspace(bob_lib.path());
    let album = bob.create_album("Bob").unwrap();
    bob.create_album_group(album, "Trip", "bob.tld").unwrap();
    let held = bob.album_group_assertion(&album).unwrap().clone();
    let id = bob.user_id();
    alice
        .trust_author(id, &bob.user_ik_public(), bob.device_directory())
        .unwrap();
    alice
        .merge_album_group_assertion(album, &held, &id)
        .unwrap();
    alice
        .note_revocation(id, &bob.revoke_own_account())
        .unwrap();
    bob.rename_album_group(album, "Taken over").unwrap();
    let later = bob.album_group_assertion(&album).unwrap().clone();
    assert!(matches!(
        alice.merge_album_group_assertion(album, &later, &id),
        Err(LifecycleError::UntrustedAuthor {
            reason: super::super::AuthorRefusal::Ended,
            ..
        })
    ));
    alice
        .merge_album_group_assertion(album, &held, &id)
        .unwrap();
    assert_eq!(alice.album_group_assertion(&album), Some(&held));
}
