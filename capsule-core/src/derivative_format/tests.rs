use super::*;

/// **The reason this module is not in `media`.** These tests compile and run under
/// `--no-default-features`, which is how `capsule-server` and `capsule-wasm` build — the two
/// crates that receive a `DerivativeManifest` they did not author. A closed set only its
/// producer can evaluate is not a closed set.
///
/// This test asserts nothing a caller could not, and that is the point: it exists so the
/// *linkage* is exercised by the `--no-default-features` build rather than assumed.
#[test]
fn the_closed_set_is_evaluable_without_the_media_feature() {
    for format in [
        DerivativeFormat::Jpeg,
        DerivativeFormat::Jxl,
        DerivativeFormat::Avif,
        DerivativeFormat::WebP,
        DerivativeFormat::Mp4,
        DerivativeFormat::SegmentIndex,
        DerivativeFormat::Segment,
        DerivativeFormat::Original,
    ] {
        assert_eq!(DerivativeFormat::parse(format.mime()), Some(format));
    }
    assert!(!DerivativeFormat::is_recognized("image/future-codec"));
    assert!(!DerivativeFormat::is_recognized(
        "embedding/ocelia-dev/semantic-search"
    ));
}

/// The key-free pair check is the closed set itself: every still role accepts exactly the
/// recognised formats, refuses everything else by naming it, and an embedding role is out of
/// the set's scope rather than a violation of it.
#[test]
fn the_key_free_pair_check_accepts_the_closed_set_and_names_the_rest() {
    for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
        for format in [
            DerivativeFormat::Jpeg,
            DerivativeFormat::Jxl,
            DerivativeFormat::Avif,
            DerivativeFormat::WebP,
        ] {
            assert_eq!(verify_blob_format(role, format.mime()), Ok(Some(format)));
        }
        for unknown in [
            "image/future-codec",
            "image/jpg",
            "IMAGE/JXL",
            "original",
            "",
        ] {
            assert_eq!(
                verify_blob_format(role, unknown),
                Err(unknown.to_owned()),
                "{role:?} must refuse {unknown:?}"
            );
        }
    }
    assert_eq!(
        verify_blob_format(
            DerivativeRole::Embedding,
            "embedding/ocelia-dev/semantic-search"
        ),
        Ok(None)
    );
    assert_eq!(
        verify_blob_format(DerivativeRole::Embedding, "image/future-codec"),
        Ok(None),
        "the embedding grammar is not this set's to judge"
    );
}

/// A video's formats belong to a preview. Its thumbnail is a still, and a segment is named by its
/// index, so a blob declares that format and no manifest does.
#[test]
fn a_video_format_is_a_previews_and_a_segment_has_no_manifest() {
    let signed = |role: DerivativeRole, format: DerivativeFormat| {
        let core = crate::crypto::provenance::DerivativeCore {
            version: crate::crypto::provenance::DERIVATIVE_MANIFEST_VERSION.into(),
            crypto_suite_id: 1,
            protocol_version: None,
            amk_version: None,
            source_asset_id: uuid::Uuid::from_u128(1),
            role,
            format: format.mime().into(),
            ciphertext_hash: crate::crypto::hash::Hash32([0; 32]),
            nonce_prefix: [0; 7],
            plaintext_size: 1,
            key_commitment: crate::crypto::hash::Hash32([0; 32]),
            chunk_root: crate::crypto::hash::Hash32([0; 32]),
            generated_by_device: uuid::Uuid::from_u128(2),
            generated_by_client: String::new(),
            model_id: None,
            model_version: None,
            generator: None,
            generated_at: String::new(),
            prior_provenance_hash: None,
            unknown: Default::default(),
        };
        let key = crate::crypto::keys::HybridSigningKey::from_seed64(&[1; 64]);
        verify_derivative_format(&core.sign(&key, &key).expect("a software key signs"))
    };
    for (format, in_a_manifest) in [
        (DerivativeFormat::Mp4, true),
        (DerivativeFormat::SegmentIndex, true),
        (DerivativeFormat::Segment, false),
    ] {
        let mime = format.mime();
        assert!(!format.is_still());
        assert!(!format.is_encodable(), "no build writes {mime}");
        assert_eq!(
            verify_blob_format(DerivativeRole::Preview, mime),
            Ok(Some(format))
        );
        assert_eq!(
            verify_blob_format(DerivativeRole::Thumbnail, mime),
            Err(mime.to_owned())
        );
        assert_eq!(
            signed(DerivativeRole::Preview, format),
            if in_a_manifest {
                Ok(Some(format))
            } else {
                Err(mime.to_owned())
            }
        );
    }
}

/// The tier an original already is follows from its dimensions, in a format every client shows.
#[test]
fn an_original_within_the_cap_is_its_own_tier() {
    let thumbnail = |w, h| original_satisfies(DerivativeRole::Thumbnail, "image/jpeg", w, h);
    assert!(thumbnail(256, 256));
    assert!(thumbnail(1, 256));
    assert!(!thumbnail(257, 1));
    assert!(!thumbnail(1, 257));
    assert!(!thumbnail(0, 0), "no dimensions say nothing");
    let preview = |w, h| original_satisfies(DerivativeRole::Preview, "image/jpeg", w, h);
    assert!(preview(3072, 2048));
    assert!(preview(1, 3072));
    assert!(!preview(3073, 1));
    assert!(!preview(1, 3073));
    assert!(!preview(0, 0), "no dimensions say nothing");
    let embedding = DerivativeRole::Embedding;
    assert!(!original_satisfies(embedding, "image/jpeg", 8, 8));
    assert_eq!(
        verify_blob_format(DerivativeRole::Thumbnail, "original"),
        Err("original".to_owned())
    );
}

/// An original in a format that some client cannot show stands for no tier, however small, and
/// neither does one of a type this version does not know.
#[test]
fn a_small_original_not_every_client_shows_is_no_tier() {
    use crate::content_type::{IMAGE_TYPES, RAW_TYPES, VIDEO_TYPES};

    let shown = ["image/jpeg", "image/png", "image/webp", "image/gif"];
    let known = [&IMAGE_TYPES[..], &RAW_TYPES, &VIDEO_TYPES].concat();
    assert!(shown.iter().all(|shown| known.contains(shown)));
    for content_type in known.into_iter().chain(["application/octet-stream", ""]) {
        for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
            assert_eq!(
                original_satisfies(role, content_type, 64, 64),
                shown.contains(&content_type),
                "{content_type}"
            );
        }
    }
}
