use super::*;
use crate::crypto::keys::HybridSigningKey;
use crate::metadata::crdt::{AddId, Stamp};

const ALBUM: Uuid = Uuid::from_u128(0xA1B);
const DEV_A: Uuid = Uuid::from_u128(0xA);
const DEV_B: Uuid = Uuid::from_u128(0xB);

fn ik() -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
}

fn named(name: &str, ts: &str, by: Uuid) -> AlbumDocV1 {
    let mut doc = AlbumDocV1::new(ALBUM);
    doc.name.set(name.to_string(), Stamp::new(1, ts, by));
    doc
}

#[test]
fn schema_is_field_zero_canonically_first() {
    let bytes = named("Trip", "2026-05-31T10:00:00Z", DEV_A).to_canonical_vec();
    assert!(
        (0xa0..=0xbb).contains(&bytes[0]),
        "expected a CBOR map head"
    );
    assert_eq!(bytes[1], 0x00, "first map key must be integer 0");
    assert_eq!(bytes[2], 0x01, "schema value 1");
}

#[test]
fn sign_verify_round_trip_through_canonical_cbor() {
    let mut doc = named("Trip", "2026-05-31T10:00:00Z", DEV_A);
    doc.labels.add(
        "family".into(),
        AddId {
            device: DEV_A,
            counter: 0,
        },
    );
    doc.sign(Author::TEST, &ik()).unwrap();
    let back =
        AlbumDocV1::from_canonical_slice(&doc.to_canonical_vec(), ALBUM_DOC_SCHEMA_V1).unwrap();
    assert_eq!(back, doc);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik())));
    assert_eq!(back.current_name(), Some("Trip"));
}

#[test]
fn unknown_keys_survive_under_the_signature() {
    let mut doc = named("Trip", "2026-05-31T10:00:00Z", DEV_A);
    doc.unknown
        .insert("cover".into(), Value::Text("future".into()));
    doc.sign(Author::TEST, &ik()).unwrap();
    let back =
        AlbumDocV1::from_canonical_slice(&doc.to_canonical_vec(), ALBUM_DOC_SCHEMA_V1).unwrap();
    assert_eq!(
        back.unknown.get("cover"),
        Some(&Value::Text("future".into()))
    );
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik())));
    let mut stripped = back;
    stripped.unknown.clear();
    assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik())));
}

#[test]
fn refuses_a_schema_newer_than_known() {
    let mut doc = AlbumDocV1::new(ALBUM);
    doc.album_doc_schema = 2;
    let bytes = doc.to_canonical_vec();
    assert!(matches!(
        AlbumDocV1::from_canonical_slice(&bytes, ALBUM_DOC_SCHEMA_V1),
        Err(DocError::SchemaTooNew {
            found: 2,
            max_known: 1
        })
    ));
}

fn signed(mut doc: AlbumDocV1) -> AlbumDocV1 {
    doc.sign(Author::TEST, &ik()).unwrap();
    doc
}

fn renamed(doc: &AlbumDocV1, name: &str, by: Uuid) -> AlbumDocV1 {
    let mut doc = doc.clone();
    doc.revise().unwrap();
    doc.name.set(
        name.to_string(),
        Stamp::new(doc.version, "2026-05-31T11:00:00Z", by),
    );
    signed(doc)
}

#[test]
fn a_change_makes_the_next_version_on_the_signed_one() {
    let first = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    assert_eq!((first.version, first.replaces), (1, None));
    let second = renamed(&first, "Lisbon", DEV_A);
    assert_eq!(second.version, 2);
    assert_eq!(second.replaces, Some(first.hash()));

    // The place in history is signed: neither field can be changed.
    let directory = DeviceDirectory::listing(Author::TEST, &ik());
    assert!(second.verify(&directory));
    let mut moved = second.clone();
    moved.version = 3;
    assert!(!moved.verify(&directory));
    let mut moved = second;
    moved.replaces = Some(hash_bytes(b"another"));
    assert!(!moved.verify(&directory));

    let mut unsigned = named("Trip", "2026-05-31T10:00:00Z", DEV_A);
    unsigned.revise().unwrap();
    assert_eq!(unsigned.version, 1, "never signed is still the first");
}

#[test]
fn a_history_that_cannot_be_is_refused() {
    let first = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    let second = renamed(&first, "Lisbon", DEV_A);
    let refused = |doc: &AlbumDocV1| {
        matches!(
            AlbumDocV1::from_canonical_slice(&doc.to_canonical_vec(), ALBUM_DOC_SCHEMA_V1),
            Err(DocError::History(_))
        )
    };
    assert!(!refused(&first) && !refused(&second));
    let mut none = first.clone();
    none.version = 0;
    assert!(refused(&none));
    let mut rootless = second.clone();
    rootless.replaces = None;
    assert!(refused(&rootless));
    let mut rooted = first.clone();
    rooted.replaces = second.replaces;
    assert!(refused(&rooted));
    // A write deeper than the version that carries it would win over every later one.
    let mut deep = first;
    deep.name.set(
        "Forever".to_string(),
        Stamp::new(2, "2026-05-31T11:00:00Z", DEV_B),
    );
    assert!(refused(&deep));
}

/// A record at the last version there is can be changed by nothing: a change and a merge that would
/// need the next one are refused and leave it as it was.
#[test]
fn no_version_follows_the_last() {
    let at = |version| {
        let mut doc = named("Trip", "2026-05-31T10:00:00Z", DEV_A);
        doc.version = version;
        doc.replaces = Some(hash_bytes(b"the one before"));
        signed(doc)
    };
    let mut before = at(u64::MAX - 1);
    before.revise().unwrap();
    assert_eq!(before.version, u64::MAX);

    let last = at(u64::MAX);
    let mut held = last.clone();
    assert!(matches!(held.revise(), Err(DocError::History(_))));
    assert_eq!(held, last);
    let other = signed(named("Lisbon", "2026-05-31T11:00:00Z", DEV_B));
    assert!(matches!(
        held.merge(&other, &SeenVersions::default()),
        Err(DocError::History(_))
    ));
    assert_eq!(held, last);
}

#[test]
fn an_older_version_changes_nothing_and_a_newer_one_is_held_as_it_is() {
    let first = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    let second = renamed(&first, "Lisbon", DEV_B);
    let mut held = second.clone();
    assert_eq!(
        held.merge(&first, &SeenVersions::default()).unwrap(),
        Merged::Stale
    );
    assert_eq!(held, second, "a replayed older version rolls nothing back");
    let mut behind = first;
    assert_eq!(
        behind.merge(&second, &SeenVersions::default()).unwrap(),
        Merged::Adopted
    );
    assert_eq!(behind, second);
}

/// The stale version is told from a concurrent one by what the reader has verified, not by its
/// number: both are version 2, and only the one taken before is refused.
#[test]
fn a_version_taken_before_is_stale_and_a_concurrent_one_is_not() {
    let first = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    let mut old = renamed(&first, "Lisbon", DEV_A);
    old.unknown.insert("cover".into(), Value::Integer(9.into()));
    let old = signed(old);
    let mut newest = renamed(&renamed(&old, "Porto", DEV_A), "Faro", DEV_A);
    newest
        .unknown
        .insert("cover".into(), Value::Integer(1.into()));
    let newest = signed(newest);
    let mut seen = SeenVersions::default();
    for version in [&first, &old, &newest] {
        assert!(seen.insert(version.version_hash()));
    }

    let mut held = newest.clone();
    assert_eq!(held.merge(&old, &seen).unwrap(), Merged::Stale);
    assert_eq!(held, newest, "not even an unknown key of it comes back");

    let mut concurrent = first;
    concurrent.revise().unwrap();
    concurrent.labels.add(
        "beach".into(),
        AddId {
            device: DEV_B,
            counter: 0,
        },
    );
    let concurrent = signed(concurrent);
    assert_eq!(concurrent.version, old.version);
    assert_eq!(held.merge(&concurrent, &seen).unwrap(), Merged::Combined);
    assert!(held.labels.value().contains("beach"));
    assert_eq!(held.current_name(), Some("Faro"));
    assert_eq!(
        (held.version, held.replaces),
        (5, Some(newest.version_hash()))
    );
}

/// Two devices that meet with no server between them: one exchange is enough, whichever merges
/// first, and the name the order places second is kept in the log.
#[test]
fn concurrent_renames_converge_in_one_exchange() {
    let first = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    let on_a = renamed(&first, "A's name", DEV_A);
    let on_b = renamed(&first, "B's name", DEV_B);
    let (mut a, mut b) = (on_a.clone(), on_b.clone());
    assert_eq!(
        a.merge(&on_b, &SeenVersions::default()).unwrap(),
        Merged::Combined
    );
    assert_eq!(
        b.merge(&on_a, &SeenVersions::default()).unwrap(),
        Merged::Combined
    );
    assert_eq!(a.name, b.name);
    assert_eq!((a.version, b.version), (3, 3));
    assert_eq!(a.current_name(), Some("B's name"));
    assert_eq!(a.name.superseded[0].value, "A's name");

    // Each signed its own version 3, with one content. Seeing the other's, both hold the same one.
    let (a, b) = (signed(a), signed(b));
    let (mut on_a, mut on_b) = (a.clone(), b.clone());
    assert_ne!(
        on_a.merge(&b, &SeenVersions::default()).unwrap(),
        Merged::Combined
    );
    assert_ne!(
        on_b.merge(&a, &SeenVersions::default()).unwrap(),
        Merged::Combined
    );
    assert_eq!(on_a, on_b);
}

#[test]
fn a_merge_that_changes_nothing_keeps_the_signature() {
    let mut a = signed(named("Trip", "2026-05-31T10:00:00Z", DEV_A));
    let same = a.clone();
    assert_eq!(
        a.merge(&same, &SeenVersions::default()).unwrap(),
        Merged::Unchanged
    );
    assert!(a.verify(&DeviceDirectory::listing(Author::TEST, &ik())));

    let b = named("Lisbon", "2026-05-31T11:00:00Z", DEV_B);
    assert_eq!(
        a.merge(&b, &SeenVersions::default()).unwrap(),
        Merged::Combined
    );
    assert!(a.signature.is_none(), "a combined record must be signed");
}

#[test]
fn merge_refuses_another_album() {
    let mut a = AlbumDocV1::new(ALBUM);
    let other = AlbumDocV1::new(Uuid::from_u128(0xFFFF));
    assert!(matches!(
        a.merge(&other, &SeenVersions::default()),
        Err(DocError::IdMismatch { .. })
    ));
}

#[test]
fn seals_under_the_amk_and_opens_only_for_its_album() {
    let amk = Amk::from_bytes([7; 32]);
    let mut doc = named("Trip", "2026-05-31T10:00:00Z", DEV_A);
    doc.sign(Author::TEST, &ik()).unwrap();
    let wire = doc.seal(&amk, crate::crypto::keys::AmkVersion(1)).unwrap();
    // The plaintext name never appears in the sealed bytes.
    assert!(!wire.windows(4).any(|w| w == b"Trip"));
    let opened = AlbumDocV1::open_sealed(&wire, &amk, &ALBUM, ALBUM_DOC_SCHEMA_V1).unwrap();
    assert_eq!(opened, doc);
    // The wrong AMK, or the wrong album id (a different blob key), does not open it.
    assert!(
        AlbumDocV1::open_sealed(
            &wire,
            &Amk::from_bytes([8; 32]),
            &ALBUM,
            ALBUM_DOC_SCHEMA_V1
        )
        .is_err()
    );
    assert!(
        AlbumDocV1::open_sealed(&wire, &amk, &Uuid::from_u128(1), ALBUM_DOC_SCHEMA_V1).is_err()
    );
}

/// The window is signed, survives a round trip, and of two replicas the longer one holds. A record
/// without one, or with one that is too short, keeps photos for 30 days.
#[test]
fn the_retention_window_is_signed_and_never_under_thirty_days() {
    const DAY: u64 = 24 * 60 * 60;
    let mut doc = AlbumDocV1::new(ALBUM);
    let without = doc.signing_bytes();
    assert_eq!(doc.default_retention_secs(), 30 * DAY);
    doc.retention_secs = Some(DAY);
    assert_eq!(doc.default_retention_secs(), 30 * DAY);
    doc.retention_secs = Some(90 * DAY);
    assert_eq!(doc.default_retention_secs(), 90 * DAY);
    assert_ne!(doc.signing_bytes(), without);
    let read = AlbumDocV1::from_canonical_slice(&doc.to_canonical_vec(), ALBUM_DOC_SCHEMA_V1);
    assert_eq!(read.unwrap(), doc);

    let mut other = AlbumDocV1::new(ALBUM);
    other.merge(&doc, &SeenVersions::default()).unwrap();
    assert_eq!(other.retention_secs, Some(90 * DAY));
}
