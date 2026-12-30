use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::domain::{BD09_FOLD_BOUND_METRES, GpsDatum};
use capsule_core::ml::{CANONICAL_PARTITION, FixtureRunner, TaskKind};
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1};
use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

/// A workspace holding one imported asset with `bytes` as its plaintext.
fn workspace_with(lib: &TempDir, src: &TempDir, bytes: &[u8]) -> (Workspace, Uuid) {
    let img = src.path().join("p.jpg");
    std::fs::write(&img, bytes).unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let id = ws.import_asset(album, &img).unwrap();
    (ws, id)
}

/// AI tags land in the **signed sidecar** as a structurally-separate namespace and
/// survive the seal → canonical-CBOR round-trip; promotion/dismissal are explicit and
/// per-tag. `add_ai_tags` succeeding at all proves the metadata↔manifest binding self-check
/// passed — the signed sidecar carrying `tags_ai` re-decrypts to the committed bytes.
#[test]
fn ai_tags_land_in_the_signed_sidecar_and_stay_namespace_separate() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let img = src.path().join("photo.jpg");
    std::fs::write(&img, b"\xFF\xD8\xFF ai-tag provenance bytes").unwrap();

    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let id = ws.import_asset(album, &img).unwrap();

    let ai = |tag: &str, ver: &str| AiTag {
        tag: tag.to_string(),
        model_id: "ocelia-dev".to_string(),
        model_version: ver.to_string(),
        unknown: Default::default(),
    };

    // One signed metadata-update carrying two AI tags at the current canonical version.
    ws.add_ai_tags(&id, vec![ai("beach", "1"), ai("sunset", "1")])
        .unwrap();

    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert!(sidecar.signature.is_some(), "the sidecar is signed");
    let ai_texts: std::collections::BTreeSet<String> =
        sidecar.tags_ai.value().into_iter().map(|t| t.tag).collect();
    assert_eq!(
        ai_texts,
        ["beach".to_string(), "sunset".to_string()]
            .into_iter()
            .collect()
    );
    assert!(
        sidecar.tags_user.value().is_empty(),
        "AI tags never touch tags_user"
    );

    // Canonical-CBOR round-trip: the signed sidecar decodes back with tags_ai intact.
    let bytes = sidecar.to_canonical_vec();
    let decoded = SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1).unwrap();
    assert_eq!(decoded.tags_ai, sidecar.tags_ai);
    assert!(decoded.signature.is_some());

    // Each AI tag is independently addressable by its add_id.
    assert_eq!(ws.ai_tags(&id).unwrap().len(), 2);

    // Promote "beach" to a user tag — a FRESH user-scoped add_id; the AI entry stays intact.
    ws.promote_ai_tag(&id, "beach").unwrap();
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert!(sidecar.tags_user.value().contains("beach"));
    assert!(
        sidecar.tags_ai.value().iter().any(|t| t.tag == "beach"),
        "promotion leaves the AI entry editable"
    );

    // Dismiss the "sunset" suggestion by its add_id; "beach" remains.
    let sunset_add = ws
        .ai_tags(&id)
        .unwrap()
        .into_iter()
        .find(|(_, t)| t.tag == "sunset")
        .unwrap()
        .0;
    ws.dismiss_ai_tag(&id, sunset_add).unwrap();
    let remaining: Vec<String> = ws
        .ai_tags(&id)
        .unwrap()
        .into_iter()
        .map(|(_, t)| t.tag)
        .collect();
    assert_eq!(remaining, vec!["beach".to_string()]);
}

/// `current_ai_tags` excludes a suggestion tagged with a superseded model version
/// (mirroring the vector-index stale rule), while the sidecar retains every AI tag.
#[test]
fn current_ai_tags_excludes_a_superseded_model_version() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let img = src.path().join("p.jpg");
    std::fs::write(&img, b"\xFF\xD8\xFF stale ai bytes").unwrap();
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("A").unwrap();
    let id = ws.import_asset(album, &img).unwrap();

    let tag = |ver: &str| AiTag {
        tag: format!("t{ver}"),
        model_id: "ocelia-dev".to_string(),
        model_version: ver.to_string(),
        unknown: Default::default(),
    };
    // One current-version suggestion ("1") and one at a superseded version ("0").
    ws.add_ai_tags(&id, vec![tag("1"), tag("0")]).unwrap();

    let reg = Registry::canonical(); // canonical ocelia-dev version is "1"
    let current: Vec<String> = ws
        .current_ai_tags(&reg, &id)
        .unwrap()
        .into_iter()
        .map(|t| t.tag)
        .collect();
    assert_eq!(
        current,
        vec!["t1".to_string()],
        "the v0 suggestion is stale-excluded from the current view"
    );
    // The sidecar retains both (it is the source of truth).
    assert_eq!(ws.ai_tags(&id).unwrap().len(), 2);
}

// ── Capture-time correction ──────────────────────────────────────────────────────

/// The capture-time write, end to end: the correction lands as a new signed revision, the
/// bundle stays in the directory the import chose, the index row follows the sidecar at
/// once, and a rebuild from disk agrees with the live row — the two projections
/// (`asset_row_from_state` and `rebuild::signed_asset_row`) name the same instant.
#[test]
fn a_capture_correction_is_a_signed_revision_that_leaves_the_bundle_in_place() {
    use crate::library::{open_library, rebuild_index};

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF capture correction bytes");

    // No EXIF in those bytes, so the import stamped the import clock — the shape of any
    // asset whose capture time was never read from EXIF.
    let before = ws.asset(&id).unwrap();
    let shard = before.capture_utc;
    let original = ws
        .original_path(&id)
        .expect("a managed asset has an original");
    assert!(original.is_file());
    assert_eq!(before.chain.records().len(), 1);
    let recorded = before.sidecar.capture_timestamp.clone();

    let corrected = Timestamp::from_second(1_000_000_000).unwrap();
    ws.set_capture_timestamp(&id, corrected).unwrap();

    // A new signed revision: one more record, a `metadata-update`, and the asset verifies.
    // The correction is the effective instant; the as-imported value is kept beside it.
    let after = ws.asset(&id).unwrap();
    assert_eq!(
        after.sidecar.effective_capture_timestamp(),
        "2001-09-09T01:46:40Z"
    );
    assert_eq!(after.sidecar.capture_timestamp, recorded);
    assert_eq!(after.chain.records().len(), 2);
    assert_eq!(
        after.chain.records().last().unwrap().manifest.core.action,
        Action::MetadataUpdate
    );
    assert!(after.sidecar.signature.is_some());
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);

    // The shard — and therefore every artifact path — is exactly where it was.
    assert_eq!(after.capture_utc, shard, "the bundle is not relocated");
    assert_eq!(ws.original_path(&id).unwrap(), original);
    assert!(original.is_file());
    assert!(!original.to_string_lossy().contains("2001-09"));

    // The live index row follows the sidecar immediately, not the shard.
    let row = ws
        .db()
        .find_by_uuid(&id.to_string())
        .unwrap()
        .expect("indexed");
    assert_eq!(row.capture_timestamp, 1_000_000_000);
    assert_eq!(row.capture_utc, Some(1_000_000_000));

    // Reopened from disk, the correction holds and the files stay reachable.
    let root = lib.path().to_path_buf();
    drop(ws);
    let ws = Workspace::open(
        &root,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let reopened = ws.asset(&id).unwrap();
    assert_eq!(
        reopened.sidecar.effective_capture_timestamp(),
        "2001-09-09T01:46:40Z"
    );
    assert_eq!(reopened.sidecar.capture_timestamp, recorded);
    // `open` derives the shard from the as-imported value, which still names the directory.
    assert_eq!(reopened.capture_utc, shard);
    assert_ne!(
        reopened.capture_utc, 1_000_000_000,
        "the shard is not the corrected instant"
    );
    assert_eq!(ws.original_path(&id).unwrap(), original);
    assert!(ws.read_plaintext(&id).is_ok());
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);

    // A rebuild from the artifacts on disk projects the same instant the live row did.
    drop(ws);
    std::fs::remove_file(root.join("index/library.sqlite")).unwrap();
    let library = open_library(&root).unwrap();
    rebuild_index(&library).unwrap();
    let rebuilt = library
        .db
        .find_by_uuid(&id.to_string())
        .unwrap()
        .expect("back in the rebuilt index");
    assert_eq!(rebuilt.capture_timestamp, 1_000_000_000);
    assert_eq!(rebuilt.capture_utc, Some(1_000_000_000));
}

/// `is_trashed` is the chain replay the workspace applies, exposed once: a soft delete
/// flips it, a restore flips it back, an unknown id is simply not in trash.
#[test]
fn is_trashed_replays_the_chain_and_is_false_for_an_unknown_id() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF trash replay bytes");
    assert!(!ws.is_trashed(&id));
    ws.soft_delete(&id, 30).unwrap();
    assert!(ws.is_trashed(&id));
    ws.restore(&id).unwrap();
    assert!(!ws.is_trashed(&id));
    assert!(!ws.is_trashed(&Uuid::now_v7()));
}

#[test]
fn a_capture_correction_on_an_unknown_asset_is_refused() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, _) = workspace_with(&lib, &src, b"\xFF\xD8\xFF some bytes");
    let err = ws
        .set_capture_timestamp(&Uuid::now_v7(), Timestamp::UNIX_EPOCH)
        .unwrap_err();
    assert!(matches!(err, LifecycleError::NotFound(_)), "{err:?}");
}

/// Re-deriving the as-imported capture time (the repair pass) leaves a user's correction as
/// the effective instant, and a user's correction leaves the re-derived value in place.
#[test]
fn re_deriving_the_imported_capture_time_never_displaces_a_user_correction() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF imported vs user bytes");

    let user = Timestamp::from_second(1_500_000_000).unwrap();
    let exif = Timestamp::from_second(1_000_000_000).unwrap();
    ws.set_capture_timestamp(&id, user).unwrap();
    ws.correct_imported_capture_timestamp(&id, ResolvedCapture::outside(exif))
        .unwrap();

    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.capture_timestamp, exif.to_string());
    assert_eq!(sidecar.effective_capture_timestamp(), user.to_string());
    assert_eq!(chain_len(&ws, &id), 3);
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    let row = ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
    assert_eq!(
        row.capture_timestamp, 1_500_000_000,
        "the user's value dates it"
    );

    let err = ws
        .correct_imported_capture_timestamp(&Uuid::now_v7(), ResolvedCapture::outside(exif))
        .unwrap_err();
    assert!(matches!(err, LifecycleError::NotFound(_)), "{err:?}");
}

/// Re-deriving the capture time replaces `capture_tz` whole, and keeps the keys a newer version put
/// inside the one it replaces.
#[test]
fn re_deriving_the_imported_capture_time_keeps_the_unknown_keys_of_its_zone() {
    use std::collections::BTreeMap;

    use capsule_core::cbor::Unknown;
    use capsule_core::domain::CaptureTzSource;
    use capsule_core::sidecar::CaptureTz;
    use ciborium::value::Value;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF a newer zone");
    let newer = BTreeMap::from([("confidence".to_owned(), Value::Integer(3.into()))]);
    let unknown = Unknown::try_from(newer).unwrap();
    ws.assets.get_mut(&id).unwrap().sidecar.capture_tz = Some(CaptureTz {
        unknown: unknown.clone(),
        ..CaptureTz::new(CaptureTzSource::Floating)
    });

    let exif = Timestamp::from_second(1_000_000_000).unwrap();
    let recovered = ResolvedCapture {
        tz: Some(CaptureTz::new(CaptureTzSource::OffsetExif)),
        ..ResolvedCapture::outside(exif)
    };
    ws.correct_imported_capture_timestamp(&id, recovered)
        .unwrap();

    let expected = CaptureTz {
        unknown,
        ..CaptureTz::new(CaptureTzSource::OffsetExif)
    };
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.capture_tz.as_ref(), Some(&expected));
    assert_eq!(sidecar.capture_source, Some(CaptureSource::Embedded));
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    drop(ws);
    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(
        ws.asset(&id).unwrap().sidecar.capture_tz.as_ref(),
        Some(&expected)
    );
}

/// A location edit is a signed `metadata-update` into the `gps_user` register: a manual fix,
/// stored verbatim in its datum, beside an as-imported `gps` it never overwrites. Clearing is
/// a stamped `None`, so the effective view has no location while the import's value stays.
#[test]
fn set_location_records_a_manual_fix_beside_the_imported_one() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF location edit bytes");
    // Give the asset an as-imported fix, as an EXIF-bearing import would have.
    let imported = Gps {
        lat: 10.0,
        lon: 20.0,
        source: GpsSource::Exif,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    };
    ws.assets.get_mut(&id).unwrap().sidecar.gps = Some(imported.clone());
    let before = chain_len(&ws, &id);

    ws.set_location(&id, 39.90869, 116.39745, GpsDatum::Gcj02)
        .unwrap();
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(
        sidecar.gps.as_ref(),
        Some(&imported),
        "the import's fix stays"
    );
    let effective = sidecar.effective_gps().expect("the edit is effective");
    assert_eq!(effective.source, GpsSource::Manual);
    assert_eq!(effective.datum, GpsDatum::Gcj02);
    assert_eq!(effective.lat.to_bits(), 39.90869_f64.to_bits());
    assert_eq!(effective.lon.to_bits(), 116.39745_f64.to_bits());
    assert_eq!(chain_len(&ws, &id), before + 1);
    assert_eq!(
        ws.asset(&id)
            .unwrap()
            .chain
            .records()
            .last()
            .unwrap()
            .manifest
            .core
            .action,
        Action::MetadataUpdate
    );
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);

    ws.clear_location(&id).unwrap();
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.effective_gps(), None);
    assert_eq!(sidecar.gps.as_ref(), Some(&imported));
    assert_eq!(chain_len(&ws, &id), before + 2);

    // Out-of-range or non-finite coordinates are refused before any record.
    for (lat, lon) in [
        (90.5, 0.0),
        (0.0, -180.5),
        (f64::NAN, 0.0),
        (0.0, f64::INFINITY),
    ] {
        assert!(matches!(
            ws.set_location(&id, lat, lon, GpsDatum::Wgs84),
            Err(LifecycleError::InvalidLocation { .. })
        ));
    }
    assert_eq!(
        chain_len(&ws, &id),
        before + 2,
        "a refused edit emits no record"
    );
    // The inclusive bounds are accepted.
    ws.set_location(&id, -90.0, 180.0, GpsDatum::Wgs84).unwrap();

    let unknown = Uuid::now_v7();
    assert!(matches!(
        ws.set_location(&unknown, 1.0, 2.0, GpsDatum::Wgs84),
        Err(LifecycleError::NotFound(_))
    ));
    assert!(matches!(
        ws.clear_location(&unknown),
        Err(LifecycleError::NotFound(_))
    ));
}

/// BD-09 is accepted on entry but never stored: a BD-09 edit is folded and lands as a `gcj02`
/// fix within the documented sub-metre bound of the point it names, under the signature.
#[test]
fn a_bd09_location_edit_is_stored_as_gcj02() {
    const METRES_PER_DEGREE: f64 = 111_320.0;
    /// Baidu's coordinates for the GCJ-02 point below.
    const BD09: (f64, f64) = (39.915_033_233_576_175, 116.403_823_024_761_45);
    const GCJ02_TRUTH: (f64, f64) = (39.90869, 116.39745);

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF bd09 edit bytes");
    let before = chain_len(&ws, &id);

    ws.set_location(&id, BD09.0, BD09.1, EntryDatum::Bd09)
        .unwrap();
    let fix = ws
        .asset(&id)
        .unwrap()
        .sidecar
        .effective_gps()
        .cloned()
        .expect("the edit is effective");
    assert_eq!(fix.datum, GpsDatum::Gcj02);
    assert_eq!(fix.source, GpsSource::Manual);
    let d_lat = (fix.lat - GCJ02_TRUTH.0) * METRES_PER_DEGREE;
    let d_lon = (fix.lon - GCJ02_TRUTH.1) * METRES_PER_DEGREE * fix.lat.to_radians().cos();
    assert!(d_lat.hypot(d_lon) < BD09_FOLD_BOUND_METRES);
    assert_eq!(chain_len(&ws, &id), before + 1);
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);

    // An out-of-range BD-09 entry is refused like any other, and nothing is written.
    assert!(matches!(
        ws.set_location(&id, 90.5, 0.0, EntryDatum::Bd09),
        Err(LifecycleError::InvalidLocation { .. })
    ));
    assert_eq!(chain_len(&ws, &id), before + 1);
}

/// L7: a caption of the limit is stored, and a longer one is refused whole and appends nothing.
#[test]
fn a_caption_over_the_limit_is_refused_and_appends_nothing() {
    use capsule_core::sidecar::MAX_CAPTION_BYTES;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF caption limit bytes");
    let longest = "é".repeat(MAX_CAPTION_BYTES / 2);
    ws.set_caption(&id, &longest).unwrap();
    let records = ws.asset(&id).unwrap().chain.records().len();

    let refused = ws.set_caption(&id, &format!("{longest}x"));
    assert!(matches!(refused, Err(LifecycleError::CaptionTooLong(4097))));
    let asset = ws.asset(&id).unwrap();
    assert_eq!(asset.sidecar.caption.get(), Some(&longest));
    assert_eq!(asset.chain.records().len(), records);
}

/// The caption and the effective location are projected onto the index row by the same signed
/// write that records them, and a rebuild from the artifacts on disk projects the same values:
/// `asset_row_from_state` and `rebuild::signed_asset_row` agree. An empty caption is no caption.
#[test]
fn caption_and_location_reach_the_index_row_and_a_rebuild_agrees() {
    use crate::library::{open_library, rebuild_index};

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF caption projection bytes");
    let row = |ws: &Workspace| ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
    assert_eq!(row(&ws).caption, None, "a fresh import has no caption");
    assert_eq!((row(&ws).latitude, row(&ws).longitude), (None, None));

    ws.set_caption(&id, "").unwrap();
    assert_eq!(row(&ws).caption, None, "an empty caption is no caption");

    ws.set_caption(&id, "golden hour").unwrap();
    ws.set_location(&id, 51.5007, -0.1246, GpsDatum::Wgs84)
        .unwrap();
    let live = row(&ws);
    assert_eq!(live.caption.as_deref(), Some("golden hour"));
    assert_eq!(live.latitude, Some(51.5007));
    assert_eq!(live.longitude, Some(-0.1246));

    let root = lib.path().to_path_buf();
    drop(ws);
    std::fs::remove_file(root.join("index/library.sqlite")).unwrap();
    let library = open_library(&root).unwrap();
    rebuild_index(&library).unwrap();
    let rebuilt = library
        .db
        .find_by_uuid(&id.to_string())
        .unwrap()
        .expect("back in the rebuilt index");
    assert_eq!(rebuilt.caption, live.caption);
    assert_eq!(rebuilt.latitude, live.latitude);
    assert_eq!(rebuilt.longitude, live.longitude);
}

/// Clearing the location clears both projected coordinates, even over an as-imported fix the
/// sidecar keeps.
#[test]
fn clearing_the_location_clears_the_projected_coordinates() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF cleared location bytes");
    ws.assets.get_mut(&id).unwrap().sidecar.gps = Some(Gps {
        lat: 10.0,
        lon: 20.0,
        source: GpsSource::Exif,
        datum: GpsDatum::Wgs84,
        unknown: Default::default(),
    });
    ws.set_caption(&id, "re-indexes the imported fix").unwrap();
    let row = ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
    assert_eq!((row.latitude, row.longitude), (Some(10.0), Some(20.0)));

    ws.clear_location(&id).unwrap();
    let row = ws.db().find_by_uuid(&id.to_string()).unwrap().unwrap();
    assert_eq!((row.latitude, row.longitude), (None, None));
}

// ── The inference seam (`ml::AiTagSink` / `ml::AssetSource`) ─────────────────────────────

/// The trait forwards must land in exactly the same place the inherent methods do. This is
/// where a silent behaviour change would hide: the orchestrator now writes through a trait,
/// so a forward that dropped tags, wrote the wrong namespace, or skipped the signed
/// `metadata-update` would not show up anywhere in `ml`.
#[test]
fn the_ai_tag_sink_impl_round_trips_tags_into_the_signed_sidecar() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF sink round-trip");

    let tag = |t: &str| AiTag {
        tag: t.to_string(),
        model_id: "ocelia-dev".to_string(),
        model_version: "1".to_string(),
        unknown: Default::default(),
    };
    // Written through the seam, not the inherent method.
    AiTagSink::add_ai_tags(&mut ws, &id, vec![tag("beach"), tag("sunset")]).unwrap();

    // …and read back through the inherent surface: same OR-set, still signed, still separate.
    let read_back: std::collections::BTreeSet<String> = ws
        .ai_tags(&id)
        .unwrap()
        .into_iter()
        .map(|(_, t)| t.tag)
        .collect();
    assert_eq!(
        read_back,
        ["beach".to_string(), "sunset".to_string()]
            .into_iter()
            .collect()
    );
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert!(
        sidecar.signature.is_some(),
        "the sink emits a signed update"
    );
    assert!(sidecar.tags_user.value().is_empty());

    // An empty batch through the seam is a no-op, exactly as the inherent method is.
    let before = ws.asset(&id).unwrap().chain.records().len();
    AiTagSink::add_ai_tags(&mut ws, &id, Vec::new()).unwrap();
    assert_eq!(ws.asset(&id).unwrap().chain.records().len(), before);

    // An unknown asset is refused rather than silently dropped.
    assert!(AiTagSink::add_ai_tags(&mut ws, &Uuid::now_v7(), vec![tag("ghost")]).is_err());
}

/// The read half: the orchestrator reaches an asset's pixels and the workspace's own catalog
/// through [`AssetSource`], so both must resolve to the inherent surfaces.
#[test]
fn the_asset_source_impl_exposes_the_same_plaintext_and_catalog() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF source bytes");

    assert_eq!(
        AssetSource::read_plaintext(&ws, &id).unwrap(),
        ws.read_plaintext(&id).unwrap()
    );
    assert!(AssetSource::read_plaintext(&ws, &Uuid::now_v7()).is_err());
    assert_eq!(
        std::ptr::from_ref(AssetSource::vector_index(&ws)),
        std::ptr::from_ref(ws.db()),
        "the seam must hand out the workspace's own catalog, not a second one"
    );
}

/// End-to-end across the inverted edge: `ml::auto_tag` drives a real `Workspace` purely
/// through the seams, and its output lands in the signed sidecar's AI namespace.
#[test]
fn orchestrated_auto_tag_writes_through_the_seam_into_the_signed_sidecar() {
    let (lib, src) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (mut ws, id) = workspace_with(&lib, &src, b"beach");
    let runner = FixtureRunner::new("cpu-reference");
    let reg = Registry::canonical();

    let assigned =
        capsule_core::ml::auto_tag(&mut ws, &runner, &reg, &id, &["beach", "city"], 0.99).unwrap();
    assert_eq!(assigned, vec!["beach".to_string()]);

    // The suggestion is in the signed sidecar, tagged with the canonical pair, and it is
    // *current* under that registry (so the stale filter admits it).
    let ai = ws.ai_tags(&id).unwrap();
    assert_eq!(ai.len(), 1);
    assert_eq!(ai[0].1.tag, "beach");
    assert!(ws.asset(&id).unwrap().sidecar.signature.is_some());
    assert_eq!(
        ws.current_ai_tags(&reg, &id)
            .unwrap()
            .into_iter()
            .map(|t| t.tag)
            .collect::<Vec<_>>(),
        vec!["beach".to_string()]
    );

    // The same workspace also serves the embedding half of the seam.
    capsule_core::ml::embed_and_store(
        &ws,
        &runner,
        &reg,
        &id,
        TaskKind::SemanticSearch,
        CANONICAL_PARTITION,
    )
    .unwrap();
    let hits =
        capsule_core::ml::semantic_search(&ws, &runner, &reg, "beach", 5, CANONICAL_PARTITION)
            .unwrap();
    assert_eq!(hits[0].asset_id, id.to_string());
}

/// The asset's provenance chain length: one record per signed lifecycle write.
fn chain_len(ws: &Workspace, id: &Uuid) -> usize {
    ws.asset(id).unwrap().chain.records().len()
}

/// An asset label follows the one label rule: NFC-equivalent spellings land as one label,
/// surrounding whitespace is trimmed, and a refused tag appends no provenance record.
#[test]
fn tag_add_normalizes_and_refuses_before_any_record() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF tag label rule bytes");

    // Decomposed "Cafe" + combining acute, padded, then the precomposed form.
    ws.tag_add(&id, "  Cafe\u{301} \n").unwrap();
    ws.tag_add(&id, "Caf\u{e9}").unwrap();
    let tags = ws.asset(&id).unwrap().sidecar.tags_user.value();
    assert_eq!(tags, ["Caf\u{e9}".to_string()].into_iter().collect());

    let before = chain_len(&ws, &id);
    let too_long = "x".repeat(257);
    for bad in ["", " \t\n", too_long.as_str()] {
        assert!(matches!(
            ws.tag_add(&id, bad),
            Err(LifecycleError::InvalidLabel(_))
        ));
    }
    assert_eq!(chain_len(&ws, &id), before, "a refused tag emits no record");
    assert_eq!(ws.asset(&id).unwrap().sidecar.tags_user.value(), tags);

    // 256 bytes is the inclusive bound.
    ws.tag_add(&id, &"x".repeat(256)).unwrap();
    assert_eq!(chain_len(&ws, &id), before + 1);
}

/// Removing a tag drops every add of it (both spellings of one label) as one signed record;
/// a tag the asset does not carry, or one the label rule refuses, appends nothing.
#[test]
fn tag_remove_drops_every_observed_add_as_one_record() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF tag remove bytes");

    ws.tag_add(&id, "Cafe\u{301}").unwrap();
    ws.tag_add(&id, "Caf\u{e9}").unwrap();
    ws.tag_add(&id, "beach").unwrap();
    let before = chain_len(&ws, &id);

    assert_eq!(ws.tag_remove(&id, " Caf\u{e9} ").unwrap(), 2);
    assert_eq!(
        chain_len(&ws, &id),
        before + 1,
        "one record for the removal"
    );
    assert_eq!(
        ws.asset(&id).unwrap().sidecar.tags_user.value(),
        ["beach".to_string()].into_iter().collect()
    );
    assert!(ws.asset(&id).unwrap().sidecar.signature.is_some());

    assert_eq!(ws.tag_remove(&id, "absent").unwrap(), 0);
    assert!(matches!(
        ws.tag_remove(&id, "   "),
        Err(LifecycleError::InvalidLabel(_))
    ));
    assert_eq!(chain_len(&ws, &id), before + 1, "nothing else is appended");
    assert!(matches!(
        ws.tag_remove(&Uuid::now_v7(), "beach"),
        Err(LifecycleError::NotFound(_))
    ));
}

/// A tag stored before the label rule, unnormalized, is removed by the spelling it is listed
/// under, and so is one the rule would refuse outright.
#[test]
fn tag_remove_matches_a_legacy_unnormalized_tag_as_stored() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF legacy tag bytes");
    for legacy in [" padded ", "   "] {
        ws.append_lifecycle(&id, Action::MetadataUpdate, None, |s, add_id| {
            s.tags_user.add(legacy.to_owned(), add_id);
        })
        .unwrap();
    }
    ws.tag_add(&id, "padded").unwrap();
    let before = chain_len(&ws, &id);

    assert_eq!(
        ws.tag_remove(&id, " padded ").unwrap(),
        2,
        "raw and normalized"
    );
    assert_eq!(
        ws.tag_remove(&id, "   ").unwrap(),
        1,
        "refused by the rule, yet stored"
    );
    assert_eq!(chain_len(&ws, &id), before + 2);
    assert!(ws.asset(&id).unwrap().sidecar.tags_user.value().is_empty());
}

/// Promotion normalizes the AI text into `tags_user`; an AI tag whose text the label rule
/// refuses cannot be promoted, emits no record, and stays intact in `tags_ai`.
#[test]
fn promote_ai_tag_applies_the_label_rule() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF promote label rule bytes");

    let ai = |tag: &str| AiTag {
        tag: tag.to_string(),
        model_id: "ocelia-dev".to_string(),
        model_version: "1".to_string(),
        unknown: Default::default(),
    };
    let too_long = "y".repeat(257);
    ws.add_ai_tags(&id, vec![ai(" beach "), ai("   "), ai(&too_long)])
        .unwrap();

    ws.promote_ai_tag(&id, " beach ").unwrap();
    assert_eq!(
        ws.asset(&id).unwrap().sidecar.tags_user.value(),
        ["beach".to_string()].into_iter().collect()
    );

    let before = chain_len(&ws, &id);
    for bad in ["   ", too_long.as_str()] {
        assert!(matches!(
            ws.promote_ai_tag(&id, bad),
            Err(LifecycleError::InvalidLabel(_))
        ));
    }
    assert_eq!(
        chain_len(&ws, &id),
        before,
        "a refused promotion emits no record"
    );
    let sidecar = &ws.asset(&id).unwrap().sidecar;
    assert_eq!(sidecar.tags_user.value().len(), 1);
    assert_eq!(
        sidecar.tags_ai.value().len(),
        3,
        "the AI entries stay intact"
    );
}

/// A rating is one signed record, reads back after a reopen, and stays on the scale.
#[test]
fn a_rating_is_signed_and_stays_on_the_scale() {
    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF rating bytes");
    let before = chain_len(&ws, &id);
    ws.set_rating(&id, 4).unwrap();
    assert_eq!(chain_len(&ws, &id), before + 1);
    assert!(matches!(
        ws.set_rating(&id, 6),
        Err(LifecycleError::InvalidRating(6))
    ));
    assert_eq!(chain_len(&ws, &id), before + 1);
    assert_eq!(
        ws.asset(&id).unwrap().sidecar.rating.get().copied(),
        Some(4)
    );
    ws.set_rating(&id, 0).unwrap();
    assert_eq!(
        ws.asset(&id).unwrap().sidecar.rating.get().copied(),
        Some(0)
    );
}

/// Recording the facts of a video replaces `video` whole, keeps the keys a newer version put inside
/// it, and changes no other key.
#[test]
fn recording_the_imported_video_changes_only_that_key_and_keeps_its_unknown_ones() {
    use std::collections::BTreeMap;

    use capsule_core::cbor::Unknown;
    use capsule_core::sidecar::VideoInfo;
    use ciborium::value::Value;

    let lib = TempDir::new().unwrap();
    let src = TempDir::new().unwrap();
    let (mut ws, id) = workspace_with(&lib, &src, b"\xFF\xD8\xFF a video's facts");
    let newer = BTreeMap::from([("rotation".to_owned(), Value::Integer(90.into()))]);
    let unknown = Unknown::try_from(newer).unwrap();
    ws.assets.get_mut(&id).unwrap().sidecar.video = Some(VideoInfo {
        unknown: unknown.clone(),
        ..VideoInfo::new(Some(b"avc1"), None, None).unwrap()
    });
    let mut expected = ws.asset(&id).unwrap().sidecar.clone();

    let read = VideoInfo::new(Some(b"hvc1"), Some([25, 1]), None).unwrap();
    ws.record_imported_video(&id, read.clone()).unwrap();

    expected.video = Some(VideoInfo { unknown, ..read });
    let head = &ws.asset(&id).unwrap().sidecar;
    // Every new revision has these two of its own.
    expected.provenance_chain_hash = head.provenance_chain_hash;
    expected.signature = head.signature.clone();
    assert_eq!(head, &expected);
    assert_eq!(chain_len(&ws, &id), 2);
    assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    drop(ws);
    let mut ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.asset(&id).unwrap().sidecar.video, expected.video);

    let unheard = ws.record_imported_video(&Uuid::now_v7(), VideoInfo::default());
    assert!(matches!(unheard, Err(LifecycleError::NotFound(_))));
}
