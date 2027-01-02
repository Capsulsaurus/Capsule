use super::*;
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::primitives::CRYPTO_SUITE_ID;
use crate::domain::CaptureTzSource;
use crate::metadata::crdt::Stamp;

pub(in crate::sidecar) fn minimal() -> SidecarV1 {
    SidecarV1 {
        sidecar_schema: SIDECAR_SCHEMA_V1,
        crypto_suite_id: CRYPTO_SUITE_ID,
        uuid: Uuid::from_u128(0x7777),
        hash: Hash32([0xAB; 32]),
        capture_timestamp: "2026-05-31T10:00:00Z".into(),
        capture_tz: None,
        capture_source: None,
        capture_timestamp_user: Lww::new(),
        import_timestamp: "2026-05-31T11:00:00Z".into(),
        content_type: "image/jpeg".into(),
        dimensions: Some(Dimensions {
            width: 4032,
            height: 3024,
            unknown: Default::default(),
        }),
        lqip: None,
        tags_user: OrSet::new(),
        tags_ai: OrSet::new(),
        caption: Lww::new(),
        rating: LwwLatest::new(),
        stack_membership: Lww::new(),
        attached_to: Lww::new(),
        regions: Regions::new(),
        cull: Lww::new(),
        hidden: Lww::new(),
        copied_from: None,
        copied_files: Default::default(),
        camera_id: Some(CameraId {
            model: "iPhone 15 Pro".into(),
            serial: "ABC123".into(),
            unknown: Default::default(),
        }),
        capture_settings: None,
        media_subtype: None,
        video: None,
        original_filename: None,
        source_times: None,
        device_id: Uuid::from_u128(0xD1),
        session_id: Uuid::from_u128(0x5E),
        gps: Some(Gps {
            lat: 40.7128,
            lon: -74.0060,
            source: GpsSource::Exif,
            datum: GpsDatum::Wgs84,
            unknown: Default::default(),
        }),
        gps_capture: None,
        gps_user: Lww::new(),
        provenance_chain_hash: Some(Hash32([0xCC; 32])),
        signed_by_user: None,
        signed_by_device: None,
        unknown: BTreeMap::new(),
        signature: None,
    }
}

#[test]
fn schema_is_field_zero_canonically_first() {
    let s = minimal();
    let bytes = s.to_canonical_vec();
    // map head (0xAX for small maps) then the first key must be integer 0 (0x00),
    // then its value (schema = 1 → 0x01).
    assert!(
        (0xa0..=0xbb).contains(&bytes[0]),
        "expected a CBOR map head"
    );
    assert_eq!(bytes[1], 0x00, "first map key must be integer 0");
    assert_eq!(bytes[2], 0x01, "schema value 1");
}

#[test]
fn sign_verify_round_trip_through_canonical_cbor() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.sign(Author::TEST, &ik).unwrap();
    assert!(s.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    let bytes = s.to_canonical_vec();
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

/// The generated LQIP (chromahash + version + dominant_color) lands in the sidecar,
/// is covered by the signature, and survives a canonical round-trip byte-identically.
#[test]
fn lqip_lands_in_signed_sidecar_and_round_trips() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.lqip = Some(Lqip {
        chromahash: vec![1, 2, 3, 4, 5, 6, 7, 8],
        format_version: 1,
        dominant_color: [10, 20, 30],
        unknown: Default::default(),
    });
    s.sign(Author::TEST, &ik).unwrap();
    assert!(s.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    let bytes = s.to_canonical_vec();
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.lqip, s.lqip);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    // Dropping the LQIP after signing invalidates the signature (it was covered).
    let mut stripped = back.clone();
    stripped.lqip = None;
    assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

#[test]
fn tampering_after_signing_breaks_verification() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.sign(Author::TEST, &ik).unwrap();
    s.content_type = "image/heic".into(); // change a field without re-signing
    assert!(!s.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

#[test]
fn unknown_fields_are_preserved_and_signed() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.unknown
        .insert("future_field".into(), Value::Text("future_value".into()));
    s.sign(Author::TEST, &ik).unwrap();

    let bytes = s.to_canonical_vec();
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(
        back.unknown.get("future_field"),
        Some(&Value::Text("future_value".into()))
    );
    // Signature still verifies (it covered the unknown field)...
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    // ...and stripping the unknown field invalidates the signature.
    let mut stripped = back.clone();
    stripped.unknown.clear();
    assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

/// What a later version says of an attached file is kept by this one, and signed.
#[test]
fn an_attachment_keeps_what_a_later_version_says_of_the_file() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    assert_eq!(s.photo(), None);
    let photo = Uuid::from_u128(7);
    let mut attachment = Attachment::to(photo);
    let later = BTreeMap::from([("written_by".to_owned(), Value::Text("an editor".into()))]);
    attachment.unknown = later.try_into().unwrap();
    let stamp = Stamp::new(1, "2026-01-01T00:00:00Z", Uuid::from_u128(8));
    s.attached_to.set(Some(attachment), stamp);
    s.sign(Author::TEST, &ik).unwrap();

    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.photo(), Some(photo));
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(back.attached_to, s.attached_to);
}

#[test]
fn refuses_a_schema_newer_than_known() {
    let mut s = minimal();
    s.sidecar_schema = 99;
    let bytes = s.to_canonical_vec();
    // A client whose max known schema is 1 refuses to read schema 99.
    assert!(SidecarV1::from_canonical_slice(&bytes, 1).is_err());
    // A future client that knows schema 99 reads it.
    assert!(SidecarV1::from_canonical_slice(&bytes, 99).is_ok());
}

#[test]
fn canonical_encoding_is_deterministic() {
    let s = minimal();
    assert_eq!(s.to_canonical_vec(), s.to_canonical_vec());
}

#[test]
fn create_sidecar_provenance_chain_hash_is_wire_absent() {
    // A create sidecar references no prior head (sealing order step 2, `H = None`), so
    // `provenance_chain_hash` encodes as an absent map key and round-trips back to `None`.
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.provenance_chain_hash = None;
    s.sign(Author::TEST, &ik).unwrap();
    let bytes = s.to_canonical_vec();
    let needle = b"provenance_chain_hash";
    assert!(
        !bytes.windows(needle.len()).any(|w| w == needle),
        "an absent prior head must not appear on the wire"
    );
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.provenance_chain_hash, None);
    assert_eq!(back, s);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    // A post-create sidecar (minimal carries `Some`) keeps the key present.
    assert!(
        minimal()
            .to_canonical_vec()
            .windows(needle.len())
            .any(|w| w == needle),
        "a present prior head must appear as a byte string on the wire"
    );
}

#[test]
fn absent_stack_membership_is_wire_absent_and_byte_stable() {
    // A never-written register is omitted from the wire, so pre-existing
    // sidecars (and stackless assets) encode byte-identically to before the
    // Lww wrap.
    let s = minimal();
    let bytes = s.to_canonical_vec();
    let needle = b"stack_membership";
    assert!(!bytes.windows(needle.len()).any(|w| w == needle));
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.stack_membership, Lww::new());
}

#[test]
fn stack_membership_round_trips_and_survives_signing() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.stack_membership.set(
        Some(StackMembership {
            stack_id: Uuid::from_u128(0x51),
            stack_type: StackType::Burst,
            role: StackRole::Primary,
            member_index: Some(0),
            unknown: Default::default(),
        }),
        Stamp::new(1, "2026-05-31T12:00:00Z", Uuid::from_u128(0xD1)),
    );
    s.sign(Author::TEST, &ik).unwrap();
    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

#[test]
fn concurrent_stack_edits_converge_order_independently() {
    // Replica A joins a stack at 10:00; replica B removes membership at
    // 11:00. Merging in either order — or replaying either op again —
    // converges on the removal: grouping is idempotent and
    // order-independent by construction (metadata doc, Convergence table).
    let membership = Some(StackMembership {
        stack_id: Uuid::from_u128(0x51),
        stack_type: StackType::Burst,
        role: StackRole::Member,
        member_index: Some(3),
        unknown: Default::default(),
    });
    let mut a: Lww<Option<StackMembership>> = Lww::new();
    a.set(
        membership.clone(),
        Stamp::new(1, "2026-05-31T10:00:00Z", Uuid::from_u128(0xA)),
    );
    let mut b: Lww<Option<StackMembership>> = Lww::new();
    b.set(
        None,
        Stamp::new(1, "2026-05-31T11:00:00Z", Uuid::from_u128(0xB)),
    );

    let mut ab = a.clone();
    ab.merge(&b);
    let mut ba = b.clone();
    ba.merge(&a);
    assert_eq!(ab.get(), ba.get());
    assert_eq!(ab.get(), Some(&None)); // the removal wins

    // Idempotent: replaying the stale join changes nothing.
    let mut replay = ab.clone();
    replay.merge(&a);
    assert_eq!(replay.get(), ab.get());
}

fn with_region() -> (SidecarV1, Uuid) {
    use crate::metadata::crdt::AddId;
    use crate::sidecar::region::{Region, RegionShape, write_region};

    let mut s = minimal();
    let region_id = Uuid::from_u128(0x7E61);
    let mut region = Region::new(RegionShape::Circle {
        cx: 0.5,
        cy: 0.25,
        r: 0.125,
    });
    region.labels.add(
        "Alice".into(),
        AddId {
            device: Uuid::from_u128(0xD1),
            counter: 41,
        },
    );
    let mut register = Lww::new();
    write_region(
        &mut register,
        Some(region),
        Stamp::new(1, "2026-05-31T12:00:00Z", Uuid::from_u128(0xD1)),
    );
    s.regions.insert(region_id, register);
    (s, region_id)
}

#[test]
fn absent_regions_are_wire_absent_and_byte_stable() {
    let bytes = minimal().to_canonical_vec();
    let needle = b"regions";
    assert!(!bytes.windows(needle.len()).any(|w| w == needle));
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert!(back.regions.is_empty());
}

#[test]
fn regions_round_trip_and_survive_signing() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let (mut s, region_id) = with_region();
    s.sign(Author::TEST, &ik).unwrap();
    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert!(back.regions.contains_key(&region_id));
    // Dropping the regions after signing invalidates the signature (they were covered).
    let mut stripped = back;
    stripped.regions.clear();
    assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

/// A client that predates `regions` decodes it into `_unknown`, re-signs after an edit of
/// its own, and hands back a sidecar a current client reads the regions from intact.
#[test]
fn an_old_client_preserves_regions_as_an_unknown_key_through_a_re_sign() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let (mut current, _) = with_region();
    current.sign(Author::TEST, &ik).unwrap();
    let bytes = current.to_canonical_vec();

    // What a pre-`regions` decoder holds: the same record with `regions` as an unknown key.
    let mut old = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    let raw = to_value(&old.regions);
    old.regions.clear();
    old.unknown.insert("regions".into(), raw);
    assert_eq!(
        old.to_canonical_vec(),
        bytes,
        "an unknown-key regions entry encodes byte-identically"
    );
    assert!(old.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    // The old client edits a field it knows and re-signs.
    old.caption.set(
        "seen by an old client".into(),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2)),
    );
    old.sign(Author::TEST, &ik).unwrap();

    let back = SidecarV1::from_canonical_slice(&old.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(back.regions, current.regions);
    assert!(back.unknown.is_empty());
    assert_eq!(
        back.caption.get().map(String::as_str),
        Some("seen by an old client")
    );
}

#[test]
fn max_add_counter_spans_region_labels() {
    let (s, _) = with_region();
    assert_eq!(s.max_add_counter_for(&Uuid::from_u128(0xD1)), Some(41));
    assert_eq!(s.max_add_counter_for(&Uuid::from_u128(0xD9)), None);
}

#[test]
fn absent_cull_and_hidden_are_wire_absent_and_byte_stable() {
    // Never-flagged assets omit both registers, so pre-existing sidecars
    // encode byte-identically to before the fields existed.
    let s = minimal();
    let bytes = s.to_canonical_vec();
    for needle in [b"cull".as_slice(), b"hidden".as_slice()] {
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "unexpected wire presence"
        );
    }
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.cull, Lww::new());
    assert_eq!(back.hidden, Lww::new());
}

#[test]
fn cull_and_hidden_round_trip_and_survive_signing() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.cull.set(
        CullFlag::Reject,
        Stamp::new(1, "2026-05-31T12:00:00Z", Uuid::from_u128(0xD1)),
    );
    s.hidden.set(
        true,
        Stamp::new(1, "2026-05-31T12:00:01Z", Uuid::from_u128(0xD1)),
    );
    s.sign(Author::TEST, &ik).unwrap();
    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert_eq!(back.cull.get(), Some(&CullFlag::Reject));
    assert_eq!(back.hidden.get(), Some(&true));
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

#[test]
fn concurrent_cull_flags_converge() {
    // Two devices flag the same asset concurrently: pick at 10:00, reject at
    // 11:00 — both merge orders converge on the later reject.
    let mut a: Lww<CullFlag> = Lww::new();
    a.set(
        CullFlag::Pick,
        Stamp::new(1, "2026-05-31T10:00:00Z", Uuid::from_u128(0xA)),
    );
    let mut b: Lww<CullFlag> = Lww::new();
    b.set(
        CullFlag::Reject,
        Stamp::new(1, "2026-05-31T11:00:00Z", Uuid::from_u128(0xB)),
    );
    let mut ab = a.clone();
    ab.merge(&b);
    let mut ba = b.clone();
    ba.merge(&a);
    assert_eq!(ab.get(), ba.get());
    assert_eq!(ab.get(), Some(&CullFlag::Reject));
}

/// A sidecar with no user correction carries neither register on the wire, so every sidecar
/// written before the registers existed encodes byte-identically, and the effective values
/// are the as-imported ones.
#[test]
fn absent_user_capture_and_location_are_wire_absent_and_byte_stable() {
    let s = minimal();
    let bytes = s.to_canonical_vec();
    for needle in [b"capture_timestamp_user".as_slice(), b"gps_user".as_slice()] {
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "unexpected wire presence"
        );
    }
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.capture_timestamp_user, Lww::new());
    assert_eq!(back.gps_user, Lww::new());
    assert_eq!(back.effective_capture_timestamp(), "2026-05-31T10:00:00Z");
    assert_eq!(back.effective_gps(), s.gps.as_ref());
}

/// Both registers round-trip under signature beside the as-imported values they override,
/// and a stamped `None` location hides the import's fix without erasing it.
#[test]
fn user_capture_and_location_round_trip_beside_the_imported_values() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    s.capture_timestamp_user.set(
        "2019-03-04T05:06:07Z".to_string(),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD1)),
    );
    let manual = Gps {
        lat: 51.5,
        lon: -0.12,
        source: GpsSource::Manual,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    };
    s.gps_user.set(
        Some(manual.clone()),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD1)),
    );
    s.sign(Author::TEST, &ik).unwrap();

    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(back.capture_timestamp, "2026-05-31T10:00:00Z");
    assert_eq!(back.effective_capture_timestamp(), "2019-03-04T05:06:07Z");
    assert_eq!(back.gps.as_ref().map(|g| g.source), Some(GpsSource::Exif));
    assert_eq!(back.effective_gps(), Some(&manual));

    // Dropping a correction after signing invalidates the signature (it was covered).
    let mut stripped = back.clone();
    stripped.gps_user = Lww::new();
    assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    // A stamped `None` is "no location" — distinct from never having edited it.
    let mut cleared = back;
    cleared.gps_user.set(
        None,
        Stamp::new(1, "2026-06-02T00:00:00Z", Uuid::from_u128(0xD1)),
    );
    assert_eq!(cleared.effective_gps(), None);
    assert!(cleared.gps.is_some(), "the import's fix is kept");
}

/// Two devices correct the same asset's capture time and location concurrently: merging the
/// registers in either order — or replaying either side — converges on the later write, and
/// the as-imported values are untouched by any of it.
#[test]
fn concurrent_capture_and_location_edits_converge_by_lww() {
    let base = minimal();
    let manual = |lat: f64| {
        Some(Gps {
            lat,
            lon: 0.0,
            source: GpsSource::Manual,
            datum: GpsDatum::Wgs84,
            unknown: Default::default(),
        })
    };
    let mut a = base.clone();
    a.capture_timestamp_user.set(
        "2019-01-01T00:00:00Z".to_string(),
        Stamp::new(1, "2026-06-01T10:00:00Z", Uuid::from_u128(0xA)),
    );
    a.gps_user.set(
        manual(1.0),
        Stamp::new(1, "2026-06-01T12:00:00Z", Uuid::from_u128(0xA)),
    );
    let mut b = base.clone();
    b.capture_timestamp_user.set(
        "2020-01-01T00:00:00Z".to_string(),
        Stamp::new(1, "2026-06-01T11:00:00Z", Uuid::from_u128(0xB)),
    );
    // Same instant as A's location write: the larger device id breaks the tie.
    b.gps_user.set(
        manual(2.0),
        Stamp::new(1, "2026-06-01T12:00:00Z", Uuid::from_u128(0xB)),
    );

    let merge = |into: &mut SidecarV1, from: &SidecarV1| {
        into.capture_timestamp_user
            .merge(&from.capture_timestamp_user);
        into.gps_user.merge(&from.gps_user);
    };
    let mut ab = a.clone();
    merge(&mut ab, &b);
    let mut ba = b.clone();
    merge(&mut ba, &a);
    for merged in [&ab, &ba] {
        assert_eq!(merged.effective_capture_timestamp(), "2020-01-01T00:00:00Z");
        assert_eq!(merged.effective_gps(), manual(2.0).as_ref());
        assert_eq!(merged.capture_timestamp, base.capture_timestamp);
        assert_eq!(merged.gps, base.gps);
    }
    assert_eq!(ab.to_canonical_vec(), ba.to_canonical_vec());

    // Replaying the losing side does not change the outcome.
    let mut replay = ab.clone();
    merge(&mut replay, &a);
    assert_eq!(
        replay.effective_capture_timestamp(),
        ab.effective_capture_timestamp()
    );
    assert_eq!(replay.effective_gps(), ab.effective_gps());
}

/// Datum-verbatim storage (WGS-84 arm): a `Wgs84` fix omits the `datum` key, so
/// the encoded `gps` value is byte-identical to the pre-`datum` known-answer shape
/// (`{lat, lon, source}`), and the whole sidecar carries no `datum` byte on the wire.
#[test]
fn wgs84_datum_is_wire_absent_and_byte_identical() {
    // The pre-`datum` known-answer wire shape of a fix: exactly `{lat, lon, source}`.
    #[derive(Serialize)]
    struct LegacyGps {
        lat: f64,
        lon: f64,
        source: GpsSource,
    }
    let legacy = LegacyGps {
        lat: 40.7128,
        lon: -74.0060,
        source: GpsSource::Exif,
    };
    let current = Gps {
        lat: 40.7128,
        lon: -74.0060,
        source: GpsSource::Exif,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    };
    let legacy_bytes = cbor::to_canonical_vec(&legacy).unwrap();
    let current_bytes = cbor::to_canonical_vec(&current).unwrap();
    assert_eq!(
        legacy_bytes, current_bytes,
        "a wgs84 datum must be wire-absent → byte-identical to the pre-datum vector"
    );

    // Whole-sidecar: the `datum` key never appears, and the fix decodes back to wgs84.
    let s = minimal();
    let bytes = s.to_canonical_vec();
    let needle = b"datum";
    assert!(
        !bytes.windows(needle.len()).any(|w| w == needle),
        "an absent (wgs84) datum must not appear on the wire"
    );
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    assert_eq!(back.gps.as_ref().unwrap().datum, GpsDatum::Wgs84);
}

/// Datum-verbatim storage (GCJ-02 arm): a populated-`datum` vector. A `gcj02` fix
/// round-trips **unconverted** (lat/lon byte-for-byte unchanged), carries the `datum`
/// key on the wire, and survives signing.
#[test]
fn gcj02_datum_round_trips_unconverted_and_survives_signing() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut s = minimal();
    // A user-entered coordinate that arrived already in China's GCJ-02 datum.
    s.gps = Some(Gps {
        lat: 39.90869,
        lon: 116.39745,
        source: GpsSource::Manual,
        datum: GpsDatum::Gcj02,
        unknown: Default::default(),
    });
    s.sign(Author::TEST, &ik).unwrap();
    assert!(s.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    let bytes = s.to_canonical_vec();
    // Populated datum is present on the wire.
    let needle = b"datum";
    assert!(
        bytes.windows(needle.len()).any(|w| w == needle),
        "a gcj02 datum must appear on the wire"
    );
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back, s);
    let gps = back.gps.as_ref().unwrap();
    // Stored verbatim — never converted at rest.
    assert_eq!(gps.datum, GpsDatum::Gcj02);
    assert_eq!(gps.lat.to_bits(), 39.90869_f64.to_bits());
    assert_eq!(gps.lon.to_bits(), 116.39745_f64.to_bits());
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
}

/// Datum-verbatim storage (BD-09 arm): BD-09 is **never a storable datum**. A
/// BD-09 input is folded at the edge and enters the sidecar as `datum = gcj02`, within
/// the documented sub-metre bound and deterministically — the same input yields a
/// byte-identical sidecar every time.
///
/// The known-answer pair is the GCJ-02 anchor from the arm above pushed through the
/// closed-form *forward* GCJ-02 → BD-09 transform; folding it must land back on the
/// anchor.
#[test]
fn bd09_input_is_folded_to_gcj02_within_bound_and_deterministically() {
    use crate::domain::{BD09_FOLD_BOUND_METRES, EntryDatum};

    /// The GCJ-02 point the BD-09 input below is the forward image of.
    const GCJ02_TRUTH: (f64, f64) = (39.90869, 116.39745);
    /// `(lat, lon)` in BD-09.
    const BD09_INPUT: (f64, f64) = (39.915_033_233_576_175, 116.403_823_024_761_45);
    /// Metres per degree of latitude, for expressing the residual as a distance.
    const METRES_PER_DEGREE: f64 = 111_320.0;

    let fold = || {
        let fix = EntryDatum::Bd09
            .to_storable(BD09_INPUT.0, BD09_INPUT.1)
            .unwrap();
        assert_eq!(fix.datum, GpsDatum::Gcj02);
        (fix.lat, fix.lon)
    };
    let (lat, lon) = fold();

    // Within the documented sub-metre bound of the true GCJ-02 point.
    let d_lat = (lat - GCJ02_TRUTH.0) * METRES_PER_DEGREE;
    let d_lon = (lon - GCJ02_TRUTH.1) * METRES_PER_DEGREE * lat.to_radians().cos();
    let error_metres = d_lat.hypot(d_lon);
    assert!(
        error_metres < BD09_FOLD_BOUND_METRES,
        "BD-09 fold must land within {BD09_FOLD_BOUND_METRES} m, got {error_metres} m"
    );

    // BD-09 never reaches the wire: what is stored is the folded GCJ-02 pair.
    let stored = |lat: f64, lon: f64| {
        let mut s = minimal();
        s.gps = Some(Gps {
            lat,
            lon,
            source: GpsSource::Manual,
            datum: GpsDatum::Gcj02,
            unknown: Default::default(),
        });
        s
    };
    let s = stored(lat, lon);
    let bytes = s.to_canonical_vec();
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    let gps = back.gps.as_ref().unwrap();
    assert_eq!(
        gps.datum,
        GpsDatum::Gcj02,
        "a folded BD-09 input stores as gcj02"
    );
    assert_ne!(
        gps.lat.to_bits(),
        BD09_INPUT.0.to_bits(),
        "BD-09 must never be stored verbatim"
    );
    assert_ne!(
        gps.lon.to_bits(),
        BD09_INPUT.1.to_bits(),
        "BD-09 must never be stored verbatim"
    );

    // Deterministic: an independent fold of the same input encodes byte-identically.
    let (again_lat, again_lon) = fold();
    assert_eq!(
        bytes,
        stored(again_lat, again_lon).to_canonical_vec(),
        "same BD-09 input must yield a byte-identical sidecar"
    );
}

fn with_capture() -> SidecarV1 {
    use crate::sidecar::gps_capture::{
        AccuracyKind, Altitude, Bearing, DatumAmbiguity, GpsAccuracy, HeightReference,
        NorthReference,
    };
    let mut s = minimal();
    s.gps_capture = Some(GpsCapture {
        alt: Some(Altitude {
            m: 111.26,
            reference: HeightReference::Msl,
            unknown: Default::default(),
        }),
        accuracy: Some(GpsAccuracy {
            m: 4.8,
            kind: AccuracyKind::Bound,
            unknown: Default::default(),
        }),
        gps_time: Some("2024-05-01T03:04:05.25Z".into()),
        direction: Some(Bearing {
            deg: 23.25,
            reference: Some(NorthReference::True),
            unknown: Default::default(),
        }),
        datum_ambiguity: Some(DatumAmbiguity::PossiblyGcj02),
        unknown: Default::default(),
    });
    s
}

/// A sidecar without capture metadata carries no `gps_capture` key: every sidecar written
/// before the key existed encodes byte-identically.
#[test]
fn absent_gps_capture_is_wire_absent_and_byte_stable() {
    let s = minimal();
    let bytes = s.to_canonical_vec();
    let needle = b"gps_capture".as_slice();
    assert!(!bytes.windows(needle.len()).any(|w| w == needle));
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.gps_capture, None);
    assert_eq!(back.to_canonical_vec(), bytes);
}

/// Every field round-trips, and so does a partial capture, each under the signature.
#[test]
fn gps_capture_round_trips_and_survives_signing() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let partial = {
        let mut s = minimal();
        s.gps_capture = Some(GpsCapture {
            gps_time: Some("2014-10-31T13:32:37Z".into()),
            ..GpsCapture::default()
        });
        s
    };
    for mut s in [with_capture(), partial] {
        s.sign(Author::TEST, &ik).unwrap();
        let bytes = s.to_canonical_vec();
        let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
        assert_eq!(back, s);
        assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
        assert_eq!(back.to_canonical_vec(), bytes, "re-emits byte for byte");
        let mut stripped = back;
        stripped.gps_capture = None;
        assert!(!stripped.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    }
}

/// System Invariant 2 for the new key: a client that predates `gps_capture` holds it as an
/// unknown key, re-signs after an edit of its own, and a current client reads the capture
/// back intact. This is why the key is top-level: inside `gps` an old decoder would have
/// dropped it.
#[test]
fn an_old_client_preserves_gps_capture_as_an_unknown_key_through_a_re_sign() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut current = with_capture();
    current.sign(Author::TEST, &ik).unwrap();
    let bytes = current.to_canonical_vec();

    // What a pre-`gps_capture` decoder holds: the same record with the key unknown.
    let mut old = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    let raw = to_value(old.gps_capture.as_ref().unwrap());
    old.gps_capture = None;
    old.unknown.insert("gps_capture".into(), raw);
    assert_eq!(
        old.to_canonical_vec(),
        bytes,
        "an unknown-key gps_capture entry encodes byte-identically"
    );
    assert!(old.verify(&DeviceDirectory::listing(Author::TEST, &ik)));

    old.caption.set(
        "seen by an old client".into(),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2)),
    );
    old.sign(Author::TEST, &ik).unwrap();

    let back = SidecarV1::from_canonical_slice(&old.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(back.gps_capture, current.gps_capture);
    assert!(back.unknown.is_empty());
}

/// Every asset imported before the key existed encodes as it did.
#[test]
fn absent_source_times_are_wire_absent_and_byte_stable() {
    let bytes = minimal().to_canonical_vec();
    assert_eq!(holding(&bytes, "source_times"), 0);
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.source_times, None);
    assert_eq!(back.to_canonical_vec(), bytes);
}

/// A reader from before `source_times` holds it as an unknown key and signs it again with an edit
/// of its own. A current one reads the times back, and what a later version adds to them.
#[test]
fn an_old_client_preserves_source_times_as_an_unknown_key_through_a_re_sign() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut current = minimal();
    let text = |text: &str| Value::Text(text.into());
    let times = Value::Map(vec![
        (text("modified"), text("2019-03-04T05:06:07.123456789Z")),
        (text("created"), text("2019-03-04T05:06:07")),
        (text("later"), text("from a later version")),
    ]);
    current.unknown.insert("source_times".into(), times);
    current.sign(Author::TEST, &ik).unwrap();
    let bytes = current.to_canonical_vec();

    let mut old = current;
    old.caption.set(
        "seen by an old client".into(),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2)),
    );
    old.sign(Author::TEST, &ik).unwrap();

    for bytes in [bytes, old.to_canonical_vec()] {
        let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
        assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
        assert!(back.unknown.is_empty());
        let times = back.source_times.as_ref().unwrap();
        assert_eq!(
            times.modified.as_deref(),
            Some("2019-03-04T05:06:07.123456789Z")
        );
        assert_eq!(times.created.as_deref(), Some("2019-03-04T05:06:07"));
        assert_eq!(times.unknown.iter().count(), 1);
        assert_eq!(back.to_canonical_vec(), bytes, "re-emits byte for byte");
    }
}

/// They are facts of the file: no reader takes either for the capture time.
#[test]
fn source_times_never_date_the_asset() {
    let mut s = minimal();
    s.capture_timestamp = "not a time".into();
    s.source_times = Some(SourceTimes {
        modified: Some("2019-03-04T05:06:07Z".into()),
        ..SourceTimes::default()
    });
    assert_eq!(s.effective_capture_time(), None);
}

/// An asset imported before `capture_source` existed encodes as it did. A reader from before it
/// keeps it as an unknown key and signs it again, and a current one reads it back.
#[test]
fn the_source_of_a_capture_time_is_additive() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut old = minimal();
    let bytes = old.to_canonical_vec();
    assert_eq!(holding(&bytes, "capture_source"), 0);
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.capture_source, None);

    for source in [
        CaptureSource::Embedded,
        CaptureSource::Exporter,
        CaptureSource::Container,
        CaptureSource::Filesystem,
        CaptureSource::ImportClock,
    ] {
        let name = Value::Text(source.as_str().into());
        old.unknown.insert("capture_source".into(), name);
        old.sign(Author::TEST, &ik).unwrap();
        let bytes = old.to_canonical_vec();
        let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
        assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
        assert_eq!(back.capture_source, Some(source));
        assert!(back.unknown.is_empty());
        assert_eq!(back.to_canonical_vec(), bytes, "re-emits byte for byte");
    }
}

/// A date stands in for a capture time until the user gives one.
#[test]
fn a_correction_ends_a_stand_in_date() {
    let mut s = minimal();
    assert_eq!(s.stand_in_date(), None, "nobody recorded where it is from");
    for source in [CaptureSource::Embedded, CaptureSource::Container] {
        s.capture_source = Some(source);
        assert_eq!(s.stand_in_date(), None);
    }
    for source in [CaptureSource::Filesystem, CaptureSource::ImportClock] {
        s.capture_source = Some(source);
        assert_eq!(s.stand_in_date(), Some(source));
    }
    let stamp = Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2));
    let time = "2001-02-03T04:05:06Z".to_owned();
    s.capture_timestamp_user.set(time, stamp);
    assert_eq!(s.stand_in_date(), None);
}

/// Every asset imported before the key existed, and every still, encodes as it did.
#[test]
fn an_absent_video_is_wire_absent_and_byte_stable() {
    let bytes = minimal().to_canonical_vec();
    assert_eq!(holding(&bytes, "video"), 0);
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.video, None);
    assert_eq!(back.to_canonical_vec(), bytes);
}

/// A reader from before `video` holds it as an unknown key and signs it again with an edit of its
/// own. A current one reads the facts back, and what a later version adds to them.
#[test]
fn an_old_client_preserves_video_as_an_unknown_key_through_a_re_sign() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut old = minimal();
    let text = |text: &str| Value::Text(text.into());
    let video = Value::Map(vec![
        (text("codec"), text("hvc1")),
        (
            text("frame_rate"),
            Value::Array(vec![30_000.into(), 1001.into()]),
        ),
        (text("duration_ms"), 7_590.into()),
        (text("later"), text("from a later version")),
    ]);
    old.unknown.insert("video".into(), video);
    old.caption.set(
        "seen by an old client".into(),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2)),
    );
    old.sign(Author::TEST, &ik).unwrap();
    let bytes = old.to_canonical_vec();

    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert!(back.unknown.is_empty());
    let video = back.video.as_ref().unwrap();
    assert_eq!(video.codec.as_deref(), Some("hvc1"));
    assert_eq!(video.frame_rate, Some([30_000, 1001]));
    assert_eq!(video.duration_ms, Some(7_590));
    assert_eq!(video.unknown.iter().count(), 1);
    assert_eq!(back.to_canonical_vec(), bytes, "re-emits byte for byte");
}

/// The capture metadata belongs to the as-imported fix: a user's location edit leaves it in
/// place, beside the edited location.
#[test]
fn a_location_edit_leaves_the_capture_metadata_untouched() {
    let mut s = with_capture();
    s.gps_user.set(
        Some(Gps {
            lat: 1.0,
            lon: 2.0,
            source: GpsSource::Manual,
            datum: GpsDatum::Wgs84,
            unknown: Default::default(),
        }),
        Stamp::new(1, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2)),
    );
    let back = SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(back.gps_capture, with_capture().gps_capture);
    assert_eq!(back.effective_gps().map(|g| g.lat), Some(1.0));
}

/// A closed-set value this reader does not know is a refusal to decode, never a silent
/// rewrite (System Invariant 3: never write what you do not understand).
#[test]
fn an_unknown_gps_capture_value_is_refused() {
    let mut s = minimal();
    s.unknown.insert(
        "gps_capture".into(),
        Value::Map(vec![(
            Value::Text("datum_ambiguity".into()),
            Value::Text("possibly-bd09".into()),
        )]),
    );
    assert!(SidecarV1::from_canonical_slice(&s.to_canonical_vec(), SIDECAR_SCHEMA_V1).is_err());
}

/// A signed sidecar that writes every key the schema knows, plus one it does not.
pub(in crate::sidecar) fn populated() -> SidecarV1 {
    use crate::metadata::crdt::AddId;

    let device = Uuid::from_u128(0xD1);
    let ts = "2026-05-31T12:00:00Z";
    let add = |counter| AddId { device, counter };
    let (with_region, _) = with_region();
    let mut s = with_capture();
    s.regions = with_region.regions;
    s.original_filename = Some("IMG_0042.HEIC".into());
    s.capture_timestamp = "2026-05-31T12:00:00+02:00".into();
    s.capture_tz = Some(CaptureTz {
        zone: Some("Europe/Berlin".into()),
        zone_db: Some("2025b".into()),
        ..CaptureTz::new(CaptureTzSource::GpsLookup)
    });
    s.media_subtype = Some(MediaSubtype::Screenshot);
    s.capture_settings = Some(CaptureSettings {
        camera_make: Some("Apple".into()),
        lens_make: Some("Apple".into()),
        lens_model: Some("back camera 6.86mm f/1.78".into()),
        focal_length: Some([686, 100]),
        focal_length_35mm: Some(24),
        f_number: Some([178, 100]),
        exposure_time: Some([1, 120]),
        iso: Some(64),
        exposure_bias: Some([-1, 3]),
        flash_fired: Some(false),
        unknown: Unknown::default(),
    });
    s.lqip = Some(Lqip {
        chromahash: vec![1, 2, 3],
        format_version: 7,
        dominant_color: [9, 8, 7],
        unknown: Default::default(),
    });
    s.tags_user.add("beach".into(), add(1));
    s.tags_user.add("old".into(), add(2));
    s.tags_user.remove(add(2)).expect("observed add");
    s.tags_ai.add(
        AiTag {
            tag: "sea".into(),
            model_id: "m".into(),
            model_version: "1".into(),
            unknown: Default::default(),
        },
        add(3),
    );
    assert!(s.caption.set(
        "before".into(),
        Stamp::new(1, "2026-05-30T12:00:00Z", device)
    ));
    assert!(s.caption.set("after".into(), Stamp::new(2, ts, device)));
    assert!(s.rating.set(4, Stamp::new(1, ts, device)));
    assert!(
        s.capture_timestamp_user
            .set("2026-05-31T09:00:00Z".into(), Stamp::new(1, ts, device))
    );
    assert!(s.gps_user.set(
        Some(Gps {
            lat: 39.9,
            lon: 116.4,
            source: GpsSource::Manual,
            datum: GpsDatum::Gcj02,
            unknown: Default::default(),
        }),
        Stamp::new(1, ts, device)
    ));
    assert!(s.stack_membership.set(
        Some(StackMembership {
            stack_id: Uuid::from_u128(0x57),
            stack_type: StackType::RawJpeg,
            role: StackRole::Primary,
            member_index: Some(2),
            unknown: Default::default(),
        }),
        Stamp::new(1, ts, device)
    ));
    assert!(s.cull.set(CullFlag::Pick, Stamp::new(1, ts, device)));
    assert!(s.hidden.set(true, Stamp::new(1, ts, device)));
    s.unknown.insert("zz_future".into(), Value::Bool(true));
    s.sign(
        Author::TEST,
        &HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]),
    )
    .unwrap();
    s
}

/// The encoding of [`populated`], pinned byte for byte: the signed bytes of every key. A change
/// here is a wire change, which breaks every stored signature.
#[test]
fn a_fully_populated_sidecar_matches_its_golden_bytes() {
    let s = populated();
    let golden = include_str!("golden_populated.hex").trim();
    assert_eq!(hex::encode(s.to_canonical_vec()), golden);
    let bytes = hex::decode(golden).expect("golden is hex");
    let back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).expect("decodes");
    assert_eq!(back, s);
    assert_eq!(back.to_canonical_vec(), bytes);
}

/// `bytes` with `zz_newer` in every map a reader keeps unknown keys of. An add id and a signature
/// are compared whole, and a region map or a set of adds is keyed by ids, so none of them has one.
/// Answers how many maps took it.
pub(in crate::sidecar) fn from_a_newer_writer(bytes: &[u8]) -> (Vec<u8>, usize) {
    fn splice(value: &mut Value, newer: &Value, taken: &mut usize) {
        match value {
            Value::Array(items) => {
                for item in items {
                    splice(item, newer, taken);
                }
            }
            Value::Map(entries) => {
                let has = |key: &str| entries.iter().any(|(k, _)| k.as_text() == Some(key));
                let whole = (has("device") && has("counter")) || (has("ed") && has("ml"));
                if whole {
                    return;
                }
                let kind = entries.len() == 1 && (has("circle") || has("rect"));
                let ids = !entries.is_empty() && entries.iter().all(|(k, _)| !k.is_text());
                for (_, value) in entries.iter_mut() {
                    splice(value, newer, taken);
                }
                if !kind && !ids {
                    entries.push((Value::Text("zz_newer".into()), newer.clone()));
                    *taken += 1;
                }
            }
            _ => {}
        }
    }
    let mut value: Value = cbor::from_slice(bytes).expect("decodes");
    let newer = Value::Tag(9, Box::new(Value::Array(vec![1.into(), Value::Null])));
    let mut taken = 0;
    splice(&mut value, &newer, &mut taken);
    (cbor::value_to_canonical_vec(&value), taken)
}

fn holding(bytes: &[u8], needle: &str) -> usize {
    let needle = needle.as_bytes();
    bytes.windows(needle.len()).filter(|w| *w == needle).count()
}

/// A newer writer may add a key to any value it knows. This build edits another field and signs
/// again, and every one of them is still there.
#[test]
fn unknown_keys_at_every_depth_survive_an_edit_and_a_re_sign() {
    let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let mut newer = populated();
    newer.unsign();
    let (bytes, taken) = from_a_newer_writer(&newer.to_canonical_vec());
    assert!(taken > 25, "only {taken} maps took a key");
    let mut read = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(read.to_canonical_vec(), bytes);

    let device = Uuid::from_u128(0xD2);
    let ts = "2026-06-01T00:00:00Z";
    assert!(read.caption.set("again".into(), Stamp::new(3, ts, device)));
    read.sign(Author::TEST, &ik).unwrap();
    let written = read.to_canonical_vec();
    assert_eq!(holding(&written, "zz_newer"), taken);
    let back = SidecarV1::from_canonical_slice(&written, SIDECAR_SCHEMA_V1).unwrap();
    assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
    assert_eq!(back, read);
}

/// An id and a signature are compared whole. What this build cannot keep it refuses, and never
/// drops.
#[test]
fn an_unknown_key_in_an_add_id_or_a_signature_refuses_the_sidecar() {
    let bytes = populated().to_canonical_vec();
    let refused = |known: [&str; 2]| {
        fn splice(value: &mut Value, known: &[&str; 2]) -> usize {
            match value {
                Value::Array(items) => items.iter_mut().map(|v| splice(v, known)).sum(),
                Value::Map(entries) => {
                    let mut taken = 0;
                    for (key, value) in entries.iter_mut() {
                        taken += splice(key, known) + splice(value, known);
                    }
                    let has = |key: &str| entries.iter().any(|(k, _)| k.as_text() == Some(key));
                    if known.iter().all(|key| has(key)) {
                        entries.push((Value::Text("zz_newer".into()), Value::Null));
                        taken += 1;
                    }
                    taken
                }
                _ => 0,
            }
        }
        let mut value: Value = cbor::from_slice(&bytes).unwrap();
        assert!(splice(&mut value, &known) > 0);
        let newer = cbor::value_to_canonical_vec(&value);
        SidecarV1::from_canonical_slice(&newer, SIDECAR_SCHEMA_V1).is_err()
    };
    assert!(refused(["device", "counter"]));
    assert!(refused(["ed", "ml"]));
}

/// A value written over another carries its unknown keys, and leaves them in the log as well.
#[test]
fn a_whole_value_write_keeps_the_unknown_keys_of_the_value_it_replaces() {
    let mut newer = populated();
    newer.unsign();
    let (bytes, _) = from_a_newer_writer(&newer.to_canonical_vec());
    let mut read = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    let stamp = || Stamp::new(9, "2026-06-01T00:00:00Z", Uuid::from_u128(0xD2));
    let pin = Gps {
        lat: 1.0,
        lon: 2.0,
        source: GpsSource::Manual,
        datum: GpsDatum::Wgs84,
        unknown: Unknown::default(),
    };
    assert!(read.gps_user.set(Some(pin), stamp()));
    let kept = |gps: &Option<Gps>| gps.as_ref().map_or(0, |gps| gps.unknown.iter().count());
    assert_eq!(kept(read.gps_user.get().unwrap()), 1);
    assert_eq!(kept(&read.gps_user.superseded[0].value), 1);

    for register in read.regions.values_mut() {
        let shape = crate::sidecar::RegionShape::Rect {
            x: 0.1,
            y: 0.1,
            w: 0.1,
            h: 0.1,
        };
        let redrawn = crate::sidecar::Region::new(shape);
        crate::sidecar::write_region(register, Some(redrawn), stamp());
        let region = crate::sidecar::live_region(register).unwrap();
        assert_eq!(region.unknown.iter().count(), 1);
        assert_eq!(region.shape_unknown.iter().count(), 1);
    }
}

/// The published schema against the wire: [`populated`] encodes exactly the described keys at
/// every depth, and a sidecar that wrote nothing encodes exactly the required ones.
#[cfg(feature = "schema")]
mod published {
    use std::collections::BTreeSet;

    use super::*;
    use crate::sidecar::schema::{Description, FieldDoc, Shape, Status, TypeDoc, describe};

    fn find<'a>(d: &'a Description, name: &str) -> Option<&'a TypeDoc> {
        d.types.iter().find(|t| t.name == name)
    }

    fn inner<'a>(ty: &'a str, wrapper: &str) -> Option<&'a str> {
        ty.strip_prefix(wrapper)?
            .strip_prefix('<')?
            .strip_suffix('>')
    }

    fn entries(v: &Value, at: &str) -> Vec<(Value, Value)> {
        v.as_map()
            .unwrap_or_else(|| panic!("{at} is not a map: {v:?}"))
            .clone()
    }

    fn key_text(k: &Value) -> String {
        k.as_text().map_or_else(|| "0".to_string(), str::to_string)
    }

    fn check_record(d: &Description, fields: &[FieldDoc], v: &Value, generic: &str, at: &str) {
        let entries = entries(v, at);
        let keys: BTreeSet<_> = entries.iter().map(|(k, _)| key_text(k)).collect();
        for key in &keys {
            assert!(
                fields.iter().any(|f| &f.key == key),
                "{at}.{key} is undescribed"
            );
        }
        for field in fields.iter().filter(|f| f.presence == "required") {
            assert!(
                keys.contains(&field.key),
                "{at}.{} is not written",
                field.key
            );
        }
        for (k, v) in &entries {
            let field = fields
                .iter()
                .find(|f| f.key == key_text(k))
                .expect("checked");
            let ty = if field.ty == "T" {
                generic.to_string()
            } else {
                field
                    .ty
                    .replace("<T>", &format!("<{generic}>"))
                    .replace(", T>", &format!(", {generic}>"))
            };
            check(d, &ty, v, &format!("{at}.{}", field.key));
        }
    }

    fn check(d: &Description, ty: &str, v: &Value, at: &str) {
        if let Some(some) = inner(ty, "Option") {
            if !v.is_null() {
                check(d, some, v, at);
            }
            return;
        }
        if let Some(item) = inner(ty, "Vec") {
            for v in v
                .as_array()
                .unwrap_or_else(|| panic!("{at} is not an array"))
            {
                check(d, item, v, at);
            }
            return;
        }
        if let Some(map) = inner(ty, "Map") {
            let (key, value) = map.split_once(", ").expect("a map has a key and a value");
            for (k, v) in entries(v, at) {
                check(d, key, &k, at);
                check(d, value, &v, at);
            }
            return;
        }
        for generic in ["Lww", "LwwLatest", "OrSet", "Stamped"] {
            if let Some(value) = inner(ty, generic) {
                let t = find(d, &format!("{generic}<T>")).expect("generic is described");
                let Shape::Record { fields } = &t.shape else {
                    panic!("{generic} is not a record")
                };
                return check_record(d, fields, v, value, at);
            }
        }
        let Some(t) = find(d, ty) else {
            let scalar = match ty {
                "String" | "RFC3339" => v.is_text(),
                "bytes" | "bytes[32]" | "UUIDv4" | "UUIDv5" | "UUIDv7" => v.is_bytes(),
                "bool" => v.is_bool(),
                "f32" | "f64" => v.is_float(),
                _ if ty.starts_with('[') => v.is_array(),
                _ if ty.starts_with('u') => v.is_integer(),
                _ => panic!("{at}: unknown type {ty}"),
            };
            assert!(scalar, "{at}: {ty} is {v:?}");
            return;
        };
        match &t.shape {
            Shape::Record { fields } => check_record(d, fields, v, "", at),
            Shape::Enum { values } => {
                let text = v.as_text().expect("an enum is text");
                assert!(values.iter().any(|x| x.value == text), "{at}: {text}");
            }
            Shape::Union { variants } => {
                let entries = entries(v, at);
                assert_eq!(entries.len(), 1, "{at}");
                let key = key_text(&entries[0].0);
                let variant = variants
                    .iter()
                    .find(|x| x.key == key)
                    .expect("a listed variant");
                check_record(d, &variant.fields, &entries[0].1, "", at);
            }
        }
    }

    fn sidecar_fields(d: &Description) -> Vec<FieldDoc> {
        let Shape::Record { fields } = &find(d, "SidecarV1").expect("described").shape else {
            panic!("SidecarV1 is not a record")
        };
        fields.clone()
    }

    fn decode(s: &SidecarV1) -> Value {
        ciborium::de::from_reader(s.to_canonical_vec().as_slice()).expect("cbor")
    }

    #[test]
    fn a_populated_sidecar_is_exactly_the_live_schema() {
        let d = describe().expect("described");
        let mut s = populated();
        s.unknown.clear();
        let stamp = Stamp::new(1, "2026-01-01T00:00:00Z", Uuid::from_u128(0x22));
        s.attached_to
            .set(Some(Attachment::to(Uuid::from_u128(0x33))), stamp);
        s.source_times = Some(SourceTimes {
            modified: Some("2026-05-31T12:00:00.5Z".into()),
            created: Some("2026-05-31T12:00:01Z".into()),
            unknown: Unknown::default(),
        });
        s.capture_source = Some(CaptureSource::Embedded);
        s.video = Some(VideoInfo {
            codec: Some("hvc1".into()),
            frame_rate: Some([30_000, 1001]),
            duration_ms: Some(7_590),
            unknown: Unknown::default(),
        });
        s.copied_from = Some(CopiedFrom {
            link: Uuid::from_u128(0x11),
            taken: [Hash32([0xCD; 32])].into(),
            unknown: Unknown::default(),
        });
        s.copied_files = [Uuid::from_u128(0x44)].into();
        let live: Vec<FieldDoc> = sidecar_fields(&d)
            .into_iter()
            .filter(|f| f.status == Status::Live)
            .collect();
        let value = decode(&s);
        check_record(&d, &live, &value, "", "SidecarV1");
        assert_eq!(entries(&value, "SidecarV1").len(), live.len());
    }

    #[test]
    fn an_empty_sidecar_is_exactly_the_required_keys() {
        let d = describe().expect("described");
        let mut s = minimal();
        s.dimensions = None;
        s.camera_id = None;
        s.gps = None;
        s.provenance_chain_hash = None;
        let value = decode(&s);
        let written: BTreeSet<_> = entries(&value, "")
            .iter()
            .map(|(k, _)| key_text(k))
            .collect();
        let required: BTreeSet<_> = sidecar_fields(&d)
            .into_iter()
            .filter(|f| f.presence == "required")
            .map(|f| f.key)
            .collect();
        assert_eq!(written, required);
    }

    #[test]
    fn a_planned_key_is_unknown_and_survives_a_re_sign() {
        let d = describe().expect("described");
        let ik = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
        let mut s = minimal();
        for field in sidecar_fields(&d) {
            if field.status == Status::Planned {
                s.unknown.insert(field.key, Value::Text("x".into()));
            }
        }
        assert!(!s.unknown.is_empty());
        let bytes = s.to_canonical_vec();
        let mut back = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).expect("decodes");
        assert_eq!(back.unknown, s.unknown);
        back.sign(Author::TEST, &ik).unwrap();
        assert!(back.verify(&DeviceDirectory::listing(Author::TEST, &ik)));
        assert_eq!(back.unknown, s.unknown);
    }
}
