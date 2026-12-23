use proptest::prelude::*;

use super::*;
use crate::ambient::testing::TestIds;
use crate::cbor::arbitrary::{from_newer_writer, unknown_keys};
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::signed_kind::SignedKind;

fn dev(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// The account that created every group here; `dev(1)`'s user.
const CREATOR: Uuid = Uuid::from_u128(0xC1);

fn asset(id: u128, capture: i64) -> AggregateAsset {
    AggregateAsset {
        asset_id: Uuid::from_u128(id),
        capture_timestamp: capture,
    }
}

/// A member constituent asserting `group_id`, reachable and unblocked, with the given assets.
fn member(
    album: Uuid,
    server: &str,
    group_id: Uuid,
    name: &str,
    ts: &str,
    device: Uuid,
    assets: Vec<AggregateAsset>,
) -> Constituent {
    Constituent {
        album_id: album,
        contributor: if device == dev(1) { CREATOR } else { device },
        home_server: server.to_string(),
        is_member: true,
        assertion: Some(AlbumGroupAssertion::new(
            group_id,
            CREATOR,
            name,
            ts,
            device,
            vec![],
        )),
        reachable: true,
        blocked: false,
        assets,
    }
}

// ── Assertion write / sign / merge ──────────────────────────────────────────────────

#[test]
fn assertion_signs_and_verifies_and_tamper_is_caught() {
    let ik = HybridSigningKey::generate();
    let gid = mint_group_id(TestIds::new(113).ids());
    let mut a =
        AlbumGroupAssertion::new(gid, CREATOR, "Trip", "2026-07-10T10:00:00Z", dev(1), vec![]);
    assert!(
        !a.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)),
        "unsigned assertion does not verify"
    );
    a.sign(&dev(8), Author::TEST, &ik).unwrap();
    assert!(a.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)));
    assert!(
        !a.verify(&dev(9), &DeviceDirectory::listing(Author::TEST, &ik)),
        "an assertion verifies only in the album it was signed for"
    );
    // A rename mutates the covered bytes: the stale signature must no longer verify.
    a.rename("Renamed", "2026-07-10T11:00:00Z", dev(1)).unwrap();
    assert!(!a.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)));
    a.sign(&dev(8), Author::TEST, &ik).unwrap();
    assert!(a.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(a.name(), Some("Renamed"));
}

/// Two devices of the creator rename the group at once: both hold one name once each has seen the
/// other's assertion.
#[test]
fn renames_on_two_devices_converge() {
    let ik = HybridSigningKey::generate();
    let gid = mint_group_id(TestIds::new(114).ids());
    let sign = |mut a: AlbumGroupAssertion| {
        a.sign(&dev(8), Author::TEST, &ik).unwrap();
        a
    };
    let base = sign(AlbumGroupAssertion::new(
        gid,
        CREATOR,
        "Trip",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![],
    ));
    let renamed = |name: &str, device| {
        let mut a = base.clone();
        a.rename(name, "2026-07-10T12:00:00Z", device).unwrap();
        sign(a)
    };
    let (mut one, mut two) = (renamed("One", dev(1)), renamed("Two", dev(2)));
    assert_eq!((one.version, one.replaces), (2, Some(base.hash())));

    assert_eq!(
        one.merge(&two, &SeenVersions::default()),
        Some(Merged::Combined)
    );
    let one = sign(one);
    assert_eq!(one.version, 3);
    assert_eq!(
        two.merge(&one, &SeenVersions::default()),
        Some(Merged::Adopted)
    );
    assert_eq!(one, two);
    assert_eq!(one.name(), Some("Two"), "the larger device");
    assert_eq!(one.group_name.superseded[0].value, "One");

    // An older version rolls nothing back.
    let mut held = one.clone();
    assert_eq!(
        held.merge(&base, &SeenVersions::default()),
        Some(Merged::Unchanged)
    );
    assert_eq!(held, one);
}

/// An assertion at the last version there is can be changed by nothing: a rename and a merge that
/// would need the next one are refused and leave it as it was.
#[test]
fn no_version_follows_the_last() {
    let ik = HybridSigningKey::generate();
    let gid = mint_group_id(TestIds::new(127).ids());
    let named = |name: &str, device| {
        AlbumGroupAssertion::new(gid, CREATOR, name, "2026-07-10T10:00:00Z", device, vec![])
    };
    let mut last = named("Trip", dev(1));
    last.version = u64::MAX;
    last.replaces = Some(hash_bytes(b"the one before"));
    last.sign(&dev(8), Author::TEST, &ik).unwrap();
    let mut held = last.clone();
    assert!(matches!(
        held.rename("Renamed", "2026-07-10T11:00:00Z", dev(1)),
        Err(DocError::History(_))
    ));
    assert_eq!(held, last);
    let mut other = named("Voyage", dev(2));
    other.sign(&dev(8), Author::TEST, &ik).unwrap();
    assert_eq!(held.merge(&other, &SeenVersions::default()), None);
    assert_eq!(held, last);
}

/// A write deeper than the assertion that carries it, which would win over every later one, does
/// not decode.
#[test]
fn an_assertion_with_a_write_deeper_than_itself_is_refused() {
    let gid = mint_group_id(TestIds::new(126).ids());
    let mut a =
        AlbumGroupAssertion::new(gid, CREATOR, "Trip", "2026-07-10T10:00:00Z", dev(1), vec![]);
    let read = |a: &AlbumGroupAssertion| {
        cbor::from_slice::<AlbumGroupAssertion>(&cbor::to_canonical_vec(a).unwrap())
    };
    assert!(read(&a).is_ok());
    a.group_name.set(
        "Forever".into(),
        Stamp::new(2, "2026-07-10T10:00:00Z", dev(2)),
    );
    assert!(read(&a).is_err());
}

#[test]
fn merge_unions_hints_and_refuses_a_different_group() {
    let gid = mint_group_id(TestIds::new(115).ids());
    let other_gid = mint_group_id(TestIds::new(116).ids());
    let mut a = AlbumGroupAssertion::new(
        gid,
        CREATOR,
        "G",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![MemberHint {
            album_id: dev(0xA),
            home_server: "alice.tld".into(),
            unknown: Default::default(),
        }],
    );
    let b = AlbumGroupAssertion::new(
        gid,
        CREATOR,
        "G",
        "2026-07-10T10:00:00Z",
        dev(2),
        vec![MemberHint {
            album_id: dev(0xB),
            home_server: "bob.tld".into(),
            unknown: Default::default(),
        }],
    );
    assert_eq!(
        a.merge(&b, &SeenVersions::default()),
        Some(Merged::Combined)
    );
    assert_eq!(a.member_hint.len(), 2, "hints unioned");
    // A merge across a different group id is refused (no cross-talk).
    let wrong = AlbumGroupAssertion::new(
        other_gid,
        CREATOR,
        "X",
        "2026-07-10T13:00:00Z",
        dev(3),
        vec![],
    );
    assert_eq!(a.merge(&wrong, &SeenVersions::default()), None);
    // Nor one that names another creator, who would then name the group.
    let mut usurped = b;
    usurped.creator = dev(0xBAD);
    assert_eq!(a.merge(&usurped, &SeenVersions::default()), None);
    assert_eq!(a.name(), Some("G"), "the wrong-group merge changed nothing");
}

/// The seal opacity is exercised end-to-end in `lifecycle.rs`; here we assert the signing
/// bytes *do* commit to the group facts (so a tamper is caught), while the sealed wire the
/// server stores carries them only inside the AEAD ciphertext.
#[test]
fn signing_bytes_commit_to_group_facts() {
    let gid = mint_group_id(TestIds::new(117).ids());
    let a = AlbumGroupAssertion::new(
        gid,
        CREATOR,
        "Secret-Trip",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![],
    );
    let bytes = a.signing_bytes(&dev(8));
    assert!(
        bytes.windows(11).any(|w| w == b"Secret-Trip"),
        "signing bytes commit to the group name"
    );
}

// ── Invite → assertion ──────────────────────────────────────────────────────────────

#[test]
fn invite_seeds_a_joiner_assertion_with_siblings() {
    let gid = mint_group_id(TestIds::new(118).ids());
    let creator_album = dev(0xC);
    let invite = AlbumGroupInvite {
        group_id: gid,
        creator: CREATOR,
        group_name: "Reunion".into(),
        siblings: vec![MemberHint {
            album_id: creator_album,
            home_server: "creator.tld".into(),
            unknown: Default::default(),
        }],
    };
    let own = dev(0x99);
    let a = invite.to_assertion(own, "joiner.tld", "2026-07-10T10:00:00Z", dev(7));
    assert!(a.asserts(gid));
    assert_eq!(a.name(), Some("Reunion"));
    assert_eq!(a.creator, CREATOR);
    // Carries the creator sibling plus the joiner's own constituent as advisory hints.
    assert!(a.member_hint.iter().any(|h| h.album_id == creator_album));
    assert!(a.member_hint.iter().any(|h| h.album_id == own));
}

// ── Aggregate view rendering ─────────────────────────────────────────────────────────

/// **Composition** (Validation bullet): N constituents asserting one group compose into one
/// capture-time-ordered view; the group name is its creator's.
#[test]
fn composition_merges_and_orders_by_capture_time() {
    let gid = mint_group_id(TestIds::new(119).ids());
    let alice = member(
        dev(1),
        "alice.tld",
        gid,
        "Alice-name",
        "2026-07-10T12:00:00Z",
        dev(1),
        vec![asset(0x10, 300), asset(0x11, 100)],
    );
    let bob = member(
        dev(2),
        "bob.tld",
        gid,
        "Bob-name",
        "2026-07-10T11:00:00Z",
        dev(2),
        vec![asset(0x20, 200)],
    );
    let view = render_aggregate(gid, CREATOR, &[alice, bob], None);

    // Every constituent's assets appear, ordered by capture time (asset_id tiebreak).
    let order: Vec<i64> = view.entries.iter().map(|e| e.capture_timestamp).collect();
    assert_eq!(order, vec![100, 200, 300]);
    assert_eq!(view.entries.len(), 3);
    // Both origins are present and reachable → not partial.
    assert_eq!(view.origins.len(), 2);
    assert!(!view.partial);
    // Alice created the group, so her name for it is shown and Bob's is not.
    assert_eq!(view.group_name.as_deref(), Some("Alice-name"));
    // Cover falls back to the newest included asset.
    assert_eq!(view.cover, Some(Uuid::from_u128(0x10)));

    // Idempotent / order-independent (grouping-convergence): re-rendering with the
    // constituents in the opposite order yields an identical view.
    let alice2 = member(
        dev(1),
        "alice.tld",
        gid,
        "Alice-name",
        "2026-07-10T12:00:00Z",
        dev(1),
        vec![asset(0x11, 100), asset(0x10, 300)],
    );
    let bob2 = member(
        dev(2),
        "bob.tld",
        gid,
        "Bob-name",
        "2026-07-10T11:00:00Z",
        dev(2),
        vec![asset(0x20, 200)],
    );
    assert_eq!(render_aggregate(gid, CREATOR, &[bob2, alice2], None), view);
}

/// **Injection refusal** (Validation bullet): an album that does NOT assert the group, and a
/// stranger's album (not a member), cannot be pulled into the view.
#[test]
fn injection_is_refused_by_the_inclusion_rule() {
    let gid = mint_group_id(TestIds::new(120).ids());
    let other_gid = mint_group_id(TestIds::new(121).ids());

    let real = member(
        dev(1),
        "alice.tld",
        gid,
        "G",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![asset(0x10, 100)],
    );
    // (a) A member album that asserts a DIFFERENT group — must not be pulled in.
    let wrong_group = member(
        dev(2),
        "bob.tld",
        other_gid,
        "Other",
        "2026-07-10T10:00:00Z",
        dev(2),
        vec![asset(0x20, 200)],
    );
    // (b) A stranger's album that asserts the RIGHT group but the user is NOT a member of
    //     (its assertion would be undecryptable in reality) — cannot inject itself.
    let stranger = Constituent {
        is_member: false,
        ..member(
            dev(3),
            "mallory.tld",
            gid,
            "G",
            "2026-07-10T10:00:00Z",
            dev(3),
            vec![asset(0x30, 50)],
        )
    };
    // (c) A member album with NO assertion at all — not part of the group.
    let no_assertion = Constituent {
        assertion: None,
        ..member(
            dev(4),
            "carol.tld",
            gid,
            "G",
            "2026-07-10T10:00:00Z",
            dev(4),
            vec![asset(0x40, 75)],
        )
    };

    let view = render_aggregate(
        gid,
        CREATOR,
        &[real, wrong_group, stranger, no_assertion],
        None,
    );
    // Only the real member's single asset is admitted.
    assert_eq!(view.entries.len(), 1);
    assert_eq!(view.entries[0].asset_id, Uuid::from_u128(0x10));
    assert_eq!(view.origins.len(), 1);
    assert_eq!(view.origins[0].home_server, "alice.tld");
}

/// **Partial view** (Validation bullet): one origin unreachable → its entries still render
/// (from the local index) flagged degraded, the aggregate is `partial`, and nothing is removed.
#[test]
fn partial_view_degrades_visibly_without_removal() {
    let gid = mint_group_id(TestIds::new(122).ids());
    let reachable = member(
        dev(1),
        "alice.tld",
        gid,
        "G",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![asset(0x10, 100)],
    );
    let down = Constituent {
        reachable: false,
        ..member(
            dev(2),
            "bob.tld",
            gid,
            "G",
            "2026-07-10T10:00:00Z",
            dev(2),
            vec![asset(0x20, 200)],
        )
    };
    let view = render_aggregate(gid, CREATOR, &[reachable, down], None);

    // Both assets still present — the unreachable origin's entry is not removed.
    assert_eq!(view.entries.len(), 2);
    let bob_entry = view
        .entries
        .iter()
        .find(|e| e.home_server == "bob.tld")
        .expect("bob's entry survives");
    assert!(
        bob_entry.degraded,
        "the unreachable origin's entry is flagged degraded"
    );
    let alice_entry = view
        .entries
        .iter()
        .find(|e| e.home_server == "alice.tld")
        .unwrap();
    assert!(!alice_entry.degraded);
    // The aggregate reports itself partial, with a per-origin indicator.
    assert!(view.partial);
    let bob_origin = view
        .origins
        .iter()
        .find(|o| o.home_server == "bob.tld")
        .unwrap();
    assert!(!bob_origin.reachable);
}

/// **Per-origin moderation drop**: blocking a server drops its constituent from the viewer's
/// aggregate, independently of the others (which are unaffected).
#[test]
fn moderation_drops_a_single_origin() {
    let gid = mint_group_id(TestIds::new(123).ids());
    let alice = member(
        dev(1),
        "alice.tld",
        gid,
        "G",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![asset(0x10, 100)],
    );
    let blocked = Constituent {
        blocked: true,
        ..member(
            dev(2),
            "spam.tld",
            gid,
            "G",
            "2026-07-10T10:00:00Z",
            dev(2),
            vec![asset(0x20, 200)],
        )
    };
    let view = render_aggregate(gid, CREATOR, &[alice, blocked], None);
    assert_eq!(view.entries.len(), 1, "the blocked origin is dropped");
    assert_eq!(view.origins.len(), 1);
    assert_eq!(view.origins[0].home_server, "alice.tld");
}

#[test]
fn cover_override_is_honored_only_when_it_names_an_included_asset() {
    let gid = mint_group_id(TestIds::new(124).ids());
    let alice = member(
        dev(1),
        "alice.tld",
        gid,
        "G",
        "2026-07-10T10:00:00Z",
        dev(1),
        vec![asset(0x10, 300), asset(0x11, 100)],
    );
    // Override to the older asset — honored because it is included.
    let view = render_aggregate(
        gid,
        CREATOR,
        std::slice::from_ref(&alice),
        Some(Uuid::from_u128(0x11)),
    );
    assert_eq!(view.cover, Some(Uuid::from_u128(0x11)));
    // An override that names an asset NOT in the aggregate falls back to the newest.
    let view = render_aggregate(gid, CREATOR, &[alice], Some(Uuid::from_u128(0xDEAD)));
    assert_eq!(view.cover, Some(Uuid::from_u128(0x10)));
}

#[test]
fn empty_aggregate_is_well_formed() {
    let gid = mint_group_id(TestIds::new(125).ids());
    let view = render_aggregate(gid, CREATOR, &[], None);
    assert!(view.entries.is_empty());
    assert!(view.origins.is_empty());
    assert_eq!(view.cover, None);
    assert_eq!(view.group_name, None);
    assert!(!view.partial);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// An assertion from a newer writer verifies over the keys it added, its hints' included, and
    /// not without them; a merge keeps them.
    #[test]
    fn an_assertion_keeps_unknown_keys_under_the_signature(unknown in unknown_keys()) {
        let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
        let hint = MemberHint {
            album_id: dev(9),
            home_server: "a.tld".into(),
            unknown: BTreeMap::new(),
        };
        let mut plain = AlbumGroupAssertion::new(dev(7), CREATOR, "Trip", "2026-07-10T10:00:00Z", dev(1), vec![hint]);
        plain.sign(&dev(8), Author::TEST, &ik).unwrap();
        let view: Value = cbor::from_slice(&plain.signing_bytes(&dev(8))).unwrap();
        let signed_bytes = from_newer_writer(&view, &unknown, &["member_hint"]);
        let signature: Value =
            cbor::from_slice(&cbor::to_canonical_vec(&ik.sign(SignedKind::GroupAssertion, &signed_bytes)).unwrap()).unwrap();
        let mut signed: Value = cbor::from_slice(&signed_bytes).unwrap();
        let with_album = cbor::to_canonical_vec(&signed).unwrap();
        prop_assert!(
            cbor::from_slice::<AlbumGroupAssertion>(&with_album).is_err(),
            "the album id is signed, never stored"
        );
        // What is stored is what is signed, less the album id.
        if let Value::Map(entries) = &mut signed {
            entries.retain(|(key, _)| key.as_text() != Some("album_id"));
        }
        let wire = from_newer_writer(
            &signed,
            &BTreeMap::from([("signature".to_owned(), signature)]),
            &[],
        );

        let received: AlbumGroupAssertion = cbor::from_slice(&wire).unwrap();
        prop_assert_eq!(&received.signing_bytes(&dev(8)), &signed_bytes);
        prop_assert!(received.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)));
        prop_assert_eq!(cbor::to_canonical_vec(&received).unwrap(), wire);
        let mut merged = plain;
        prop_assert!(merged.merge(&received, &SeenVersions::default()).is_some());
        prop_assert_eq!(
            merged.unknown.keys().collect::<Vec<_>>(),
            unknown.keys().collect::<Vec<_>>()
        );
        let mut stripped = received;
        stripped.unknown.clear();
        prop_assert!(!stripped.verify(&dev(8), &DeviceDirectory::listing(Author::TEST, &ik)));
    }
}
