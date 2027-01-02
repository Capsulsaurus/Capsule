use std::collections::BTreeMap;

use serde_bytes::ByteArray;

use super::*;
use crate::crypto::encryption::encrypt_asset_vec_with_prefix;
use crate::crypto::keys::HybridSigningKey;
use crate::crypto::primitives::Argon2Params;
use crate::crypto::rng;
use crate::sharing::{encapsulate_scope, generate_opaque_id};

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};
const PLAINTEXT: &[u8] = b"a shared photo";

/// The asset whose file is [`ciphertext`] of the same `tag`.
fn shared_asset(tag: u8) -> SharedAsset {
    SharedAsset {
        asset_id: Uuid::from_u128(u128::from(tag)),
        content_hash: hash_bytes(&ciphertext(tag)),
        content_type: "image/png".to_owned(),
        size: PLAINTEXT.len() as u64,
        key_epoch: 0,
        nonce_prefix: [tag; NONCE_PREFIX_LEN],
        sidecar: None,
    }
}

/// A link over the assets `tags`, each under the key of its own tag.
struct Link {
    keys: LinkKeys,
    opaque_id: [u8; OPAQUE_ID_LEN],
    wrapped: WrappedScope,
    assets: Vec<SharedAsset>,
}

impl Link {
    fn over(tags: &[u8], passphrase: Option<&str>) -> Self {
        let keys = LinkKeys::generate();
        let opaque_id = generate_opaque_id();
        let assets: Vec<_> = tags.iter().map(|tag| shared_asset(*tag)).collect();
        let material = ScopeMaterial {
            kind: ScopeKind::Album,
            file_keys: tags
                .iter()
                .map(|tag| {
                    (
                        Uuid::from_u128(u128::from(*tag)),
                        ByteArray::new([*tag; 32]),
                    )
                })
                .collect(),
        };
        let wrapped =
            encapsulate_scope(&material, &keys.secret, &opaque_id, passphrase, FAST).unwrap();
        Self {
            keys,
            opaque_id,
            wrapped,
            assets,
        }
    }

    fn publish(&self) -> SharePublication {
        publish_share(
            &self.wrapped,
            &self.keys,
            &self.opaque_id,
            Some("2030-01-01T00:00:00Z".to_owned()),
            self.assets.clone(),
        )
        .unwrap()
    }

    fn open(&self, blob: &[u8]) -> Result<ShareReader, SharingError> {
        ShareReader::open(blob, self.opaque_id, self.keys.fragment())
    }

    fn record(&self) -> ShareMetadata {
        self.open(&self.publish().metadata_blob)
            .unwrap()
            .record()
            .clone()
    }
}

/// The file of the asset `tag`, as the server serves it.
fn ciphertext(tag: u8) -> Vec<u8> {
    let id = StreamId::without_epoch([tag; NONCE_PREFIX_LEN]);
    encrypt_asset_vec_with_prefix(&[tag; 32], id, PLAINTEXT).1
}

/// #614: a link-only link carries its scope inside the sealed record, which opens with the
/// URL alone; nothing goes to the server's wrapped-secret slot.
#[test]
fn a_link_only_publication_opens_with_the_url_alone() {
    let link = Link::over(&[1, 2], None);
    let publication = link.publish();
    assert_eq!(publication.wrapped_secret, None);
    assert_eq!(
        publication.metadata_hash,
        hash_bytes(&publication.metadata_blob),
        "the metadata hash is the blob's content address"
    );
    assert_eq!(
        publication.serves,
        [
            publication.metadata_hash,
            link.assets[0].content_hash,
            link.assets[1].content_hash
        ],
    );

    let reader = link.open(&publication.metadata_blob).unwrap();
    assert!(!reader.needs_passphrase());
    let record = reader.record();
    assert_eq!(record.assets, link.assets);
    assert_eq!(record.expires_at.as_deref(), Some("2030-01-01T00:00:00Z"));
    let open = reader.unlock(None, None).unwrap();
    assert_eq!(open.kind(), ScopeKind::Album);
    for tag in [1, 2] {
        let id = Uuid::from_u128(u128::from(tag));
        assert_eq!(open.decrypt(&id, &ciphertext(tag)).unwrap(), PLAINTEXT);
    }
    // Another covered asset's file under this one's id, and an asset the link does not cover.
    assert_eq!(
        open.decrypt(&Uuid::from_u128(1), &ciphertext(2)),
        Err(SharingError::NotAuthentic)
    );
    assert_eq!(
        open.decrypt(&Uuid::from_u128(3), &ciphertext(3)),
        Err(SharingError::ScopeUnavailable)
    );
}

/// Everyone with the link holds the file's key, so a file sealed under it is not the listed one
/// unless it is at the listed address. One that is, of a format this build does not read, says so.
#[test]
fn a_file_is_held_to_its_address_before_it_is_opened() {
    let mut link = Link::over(&[1], None);
    let id = StreamId::without_epoch([1; NONCE_PREFIX_LEN]);
    let (_, other) = encrypt_asset_vec_with_prefix(&[1; 32], id, b"another photo..");
    let mut newer = ciphertext(1);
    newer[4] = 0xFF;
    let asset_id = Uuid::from_u128(1);
    let open = |link: &Link| {
        link.open(&link.publish().metadata_blob)
            .unwrap()
            .unlock(None, None)
            .unwrap()
    };
    for forged in [&other, &newer] {
        assert_eq!(
            open(&link).decrypt(&asset_id, forged),
            Err(SharingError::NotAuthentic)
        );
    }
    link.assets[0].content_hash = hash_bytes(&newer);
    assert_eq!(
        open(&link).decrypt(&asset_id, &newer),
        Err(SharingError::Unsupported)
    );
}

/// #614: a passphrase link's scope never enters the fragment-sealed record — it goes to the
/// server's wrapped-secret slot, and the record names it.
#[test]
fn a_passphrase_publication_keeps_its_scope_out_of_the_record() {
    let link = Link::over(&[3], Some("pw"));
    let publication = link.publish();
    let secret = publication
        .wrapped_secret
        .as_deref()
        .expect("a passphrase link has a wrapped secret");
    let reader = link.open(&publication.metadata_blob).unwrap();
    assert!(reader.needs_passphrase());
    assert_eq!(
        reader.record().scope,
        ScopeSource::Served(hash_bytes(secret)),
        "the fragment alone must not open it"
    );
    for (served, passphrase) in [(None, Some("pw")), (Some(secret), None)] {
        assert_eq!(
            reader.unlock(served, passphrase).unwrap_err(),
            SharingError::PassphraseRequired
        );
    }
    assert_eq!(
        reader.unlock(Some(secret), Some("wrong")).unwrap_err(),
        SharingError::WrongPassphrase
    );
    let open = reader.unlock(Some(secret), Some("pw")).unwrap();
    assert_eq!(
        open.decrypt(&Uuid::from_u128(3), &ciphertext(3)).unwrap(),
        PLAINTEXT
    );
}

/// #1364: someone with the whole URL, the secret included, still cannot publish a record of their
/// own under it, nor swap the wrapped scope of a passphrase link.
#[test]
fn a_record_or_scope_the_links_key_did_not_sign_is_refused() {
    let link = Link::over(&[4], None);
    let genuine = link.publish().metadata_blob;
    let forger = LinkKeys {
        secret: link.keys.secret,
        signing: HybridSigningKey::generate(),
    };
    let record = link.record();
    let forged = seal_record(&record, &forger, &link.opaque_id).unwrap();
    assert_eq!(link.open(&forged).unwrap_err(), SharingError::NotAuthentic);

    // The link's own key named beside another key's signature, and beside other bytes.
    let plaintext = open_blob(&metadata_key(&link.keys.secret, &link.opaque_id), &genuine).unwrap();
    let mut signed: SignedRecord = cbor::from_slice(&plaintext).unwrap();
    let reseal = |signed: &SignedRecord| {
        seal_blob(
            &metadata_key(&link.keys.secret, &link.opaque_id),
            NO_EPOCH,
            &cbor::to_canonical_vec(signed).unwrap(),
        )
        .unwrap()
    };
    let good = std::mem::replace(
        &mut signed.signature,
        forger.signing.sign(SignedKind::ShareRecord, &signed.record),
    );
    assert_eq!(
        link.open(&reseal(&signed)).unwrap_err(),
        SharingError::NotAuthentic
    );
    signed.signature = good;
    let longer = ShareMetadata {
        expires_at: Some("2040-01-01T00:00:00Z".to_owned()),
        ..record
    };
    signed.record = cbor::to_canonical_vec(&longer).unwrap();
    assert_eq!(
        link.open(&reseal(&signed)).unwrap_err(),
        SharingError::NotAuthentic
    );

    // Another scope behind the same passphrase, which would hand the viewer other keys. It is
    // refused before the passphrase is used, so its cost is never paid either.
    let link = Link::over(&[5], Some("pw"));
    let reader = link.open(&link.publish().metadata_blob).unwrap();
    let mut other = Link::over(&[5], Some("pw"));
    other.opaque_id = link.opaque_id;
    let swapped = other.publish().wrapped_secret.unwrap();
    for passphrase in [Some("pw"), None] {
        assert_eq!(
            reader.unlock(Some(&swapped), passphrase).unwrap_err(),
            SharingError::NotAuthentic
        );
    }
}

/// The record is bound to its URL: another secret, another opaque id, or a flipped byte
/// does not open it, and all three are the same `Crypto` refusal.
#[test]
fn share_metadata_opens_only_under_its_own_url() {
    let link = Link::over(&[1], None);
    let blob = link.publish().metadata_blob;
    let fragment = link.keys.fragment();
    let mut other = fragment.clone();
    other.secret = rng::random_array();
    let mut tampered = blob.clone();
    *tampered.last_mut().unwrap() ^= 1;
    for (blob, id, fragment) in [
        (&blob, generate_opaque_id(), &fragment),
        (&blob, link.opaque_id, &other),
        (&tampered, link.opaque_id, &fragment),
    ] {
        assert!(matches!(
            ShareReader::open(blob, id, fragment.clone()),
            Err(SharingError::Crypto(_))
        ));
    }
}

/// A record that opens but breaks a rule is `Malformed`, never silently accepted, signed or not:
/// another version, and a passphrase scope inside the record.
#[test]
fn a_record_that_breaks_a_rule_is_malformed() {
    let link = Link::over(&[4], None);
    let good = link.record();
    let seal = |record: &ShareMetadata| seal_record(record, &link.keys, &link.opaque_id).unwrap();
    assert!(link.open(&seal(&good)).is_ok());

    let old = ShareMetadata {
        version: "share-metadata/v1".to_owned(),
        ..good.clone()
    };
    let passphrase = ShareMetadata {
        scope: ScopeSource::Record(Link::over(&[4], Some("pw")).wrapped.clone()),
        ..good
    };
    for record in [old, passphrase] {
        assert!(matches!(
            link.open(&seal(&record)),
            Err(SharingError::Malformed(_))
        ));
    }
    let key = metadata_key(&link.keys.secret, &link.opaque_id);
    let not_a_record = seal_blob(&key, NO_EPOCH, b"\x01").unwrap();
    assert!(matches!(
        link.open(&not_a_record),
        Err(SharingError::Malformed(_))
    ));
}

/// The metadata key and the scope-wrap key are separate HKDF labels over the same inputs.
#[test]
fn the_metadata_key_is_not_the_scope_wrap_key() {
    let (secret, opaque_id) = ([7; LINK_SECRET_LEN], [9; OPAQUE_ID_LEN]);
    assert_ne!(
        metadata_key(&secret, &opaque_id),
        crate::sharing::link_wrap_key(&secret, &opaque_id)
    );
}

/// A sidecar for the asset `shared_asset(tag)` names.
#[cfg(feature = "native")]
fn sidecar_for(tag: u8) -> crate::sidecar::SidecarV1 {
    use crate::metadata::crdt::{Lww, LwwLatest, OrSet};
    crate::sidecar::SidecarV1 {
        sidecar_schema: crate::sidecar::SIDECAR_SCHEMA_V1,
        crypto_suite_id: crate::crypto::primitives::CRYPTO_SUITE_ID,
        uuid: Uuid::from_u128(u128::from(tag)),
        hash: crate::crypto::hash::Hash32([tag; 32]),
        capture_timestamp: "2026-05-31T10:00:00Z".into(),
        capture_tz: None,
        capture_source: None,
        capture_timestamp_user: Lww::new(),
        import_timestamp: "2026-05-31T11:00:00Z".into(),
        content_type: "image/png".into(),
        dimensions: None,
        lqip: None,
        tags_user: OrSet::new(),
        tags_ai: OrSet::new(),
        caption: Lww::new(),
        rating: LwwLatest::new(),
        stack_membership: Lww::new(),
        attached_to: Lww::new(),
        regions: crate::sidecar::Regions::new(),
        cull: Lww::new(),
        hidden: Lww::new(),
        copied_from: None,
        copied_files: Default::default(),
        camera_id: None,
        capture_settings: None,
        media_subtype: None,
        video: None,
        original_filename: None,
        source_times: None,
        device_id: Uuid::nil(),
        session_id: Uuid::nil(),
        gps: None,
        gps_capture: None,
        gps_user: Lww::new(),
        provenance_chain_hash: None,
        signed_by_user: None,
        signed_by_device: None,
        unknown: BTreeMap::new(),
        signature: None,
    }
}

/// #432: an asset's export sidecar travels sealed inside the record and decodes back on the
/// recipient side.
#[test]
#[cfg(feature = "native")]
fn an_export_sidecar_travels_inside_the_sealed_record() {
    let sidecar = sidecar_for(1);
    let mut link = Link::over(&[1], None);
    link.assets[0].sidecar = Some(sidecar.to_canonical_vec());
    assert_eq!(
        link.record().assets[0].exported_sidecar(),
        Ok(Some(sidecar))
    );
    assert_eq!(shared_asset(1).exported_sidecar(), Ok(None));
}

/// #432: a sidecar that does not decode, or names another asset, is refused by the reader.
#[test]
#[cfg(feature = "native")]
fn a_foreign_or_corrupt_export_sidecar_is_malformed() {
    let foreign = SharedAsset {
        sidecar: Some(sidecar_for(2).to_canonical_vec()),
        ..shared_asset(1)
    };
    assert!(matches!(
        foreign.exported_sidecar(),
        Err(SharingError::Malformed(_))
    ));
    let corrupt = SharedAsset {
        sidecar: Some(vec![0xFF, 0x00]),
        ..shared_asset(1)
    };
    assert!(matches!(
        corrupt.exported_sidecar(),
        Err(SharingError::Malformed(_))
    ));
}

/// A link's record has its own, smaller bound: the issuer publishes none over it, and a recipient
/// opens none, though its tag verifies. The scope behind a passphrase has the same one.
#[test]
fn a_share_record_over_its_bound_is_neither_published_nor_opened() {
    use crate::sharing::MAX_SHARE_RECORD_LEN;

    let link = Link::over(&[], None);
    let long = "x".repeat(MAX_SHARE_RECORD_LEN);
    let publish = |scope: &WrappedScope, expires_at| {
        publish_share(scope, &link.keys, &link.opaque_id, expires_at, Vec::new())
    };
    assert!(matches!(
        publish(&link.wrapped, Some(long)),
        Err(SharingError::TooLarge(len)) if len > MAX_SHARE_RECORD_LEN
    ));

    let mut scope = Link::over(&[], Some("pw")).wrapped;
    let WrappedScope::Passphrase { wrapped } = &mut scope else {
        panic!("a link with a passphrase has two layers");
    };
    wrapped.ciphertext = vec![0; MAX_SHARE_RECORD_LEN];
    assert!(matches!(
        publish(&scope, None),
        Err(SharingError::TooLarge(len)) if len > MAX_SHARE_RECORD_LEN
    ));

    let key = metadata_key(&link.keys.secret, &link.opaque_id);
    let sealed = seal_blob(&key, NO_EPOCH, &vec![0; MAX_SHARE_RECORD_LEN]).unwrap();
    assert_eq!(
        link.open(&sealed).unwrap_err(),
        SharingError::TooLarge(sealed.len())
    );
}
