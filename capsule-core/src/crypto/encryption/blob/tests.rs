use super::*;
use crate::crypto::encryption::{BLOB_MAGIC, NO_EPOCH};

const KEY: [u8; 32] = [0x42; 32];

#[test]
fn seal_open_round_trip() {
    let plaintext = b"deterministic CBOR sidecar bytes";
    let wire = seal_blob(&KEY, NO_EPOCH, plaintext).unwrap();
    assert_eq!(open_blob(&KEY, &wire).unwrap(), plaintext);
}

#[test]
fn wire_format_layout_is_exact() {
    let wire = seal_blob(&KEY, NO_EPOCH, b"abc").unwrap();
    assert_eq!(wire[..4], [0x89, b'C', b'P', b'B']);
    // Version 1, single-shot, suite 0x0001 and no epoch, all big-endian.
    assert_eq!(wire[4..12], [1, 2, 0, 1, 0, 0, 0, 0]);
    assert_eq!(wire.len(), 56 + 3 + 16);
    assert_eq!(blob_commitment(&wire).unwrap().0, wire[24..56]);
}

#[test]
fn empty_plaintext_is_well_formed() {
    let wire = seal_blob(&KEY, NO_EPOCH, b"").unwrap();
    assert_eq!(wire.len(), MIN_BLOB_LEN);
    assert_eq!(open_blob(&KEY, &wire).unwrap(), b"");
}

#[test]
fn ciphertext_hash_covers_entire_wire() {
    let wire = seal_blob(&KEY, NO_EPOCH, b"payload").unwrap();
    assert_eq!(blob_ciphertext_hash(&wire), hash::hash_bytes(&wire));
    // Flipping any byte (even in the header) changes the content hash.
    let mut t = wire.clone();
    t[0] ^= 0x01;
    assert_ne!(blob_ciphertext_hash(&t), blob_ciphertext_hash(&wire));
}

#[test]
fn fresh_nonce_per_seal() {
    let a = seal_blob(&KEY, NO_EPOCH, b"same").unwrap();
    let b = seal_blob(&KEY, NO_EPOCH, b"same").unwrap();
    assert_ne!(a, b, "each seal must draw a fresh nonce");
    // Nonce field differs.
    assert_ne!(&a[12..24], &b[12..24]);
}

#[test]
fn tamper_and_wrong_key_rejected() {
    let wire = seal_blob(&KEY, NO_EPOCH, b"secret").unwrap();
    let mut t = wire.clone();
    let last = t.len() - 1;
    t[last] ^= 0x01;
    assert!(open_blob(&KEY, &t).is_err());
    assert!(open_blob(&[0u8; 32], &wire).is_err());
}

#[test]
fn unknown_suite_id_fails_closed_before_decrypt() {
    let mut wire = seal_blob(&KEY, NO_EPOCH, b"x").unwrap();
    wire[6] = 0xff;
    wire[7] = 0xff;
    assert_eq!(
        open_blob(&KEY, &wire),
        Err(CryptoError::Header(HeaderError::Unsupported {
            field: "crypto suite",
            value: 0xffff
        }))
    );
}

#[test]
fn blob_nonce_reads_the_header_nonce() {
    let nonce = [0xA5u8; NONCE_LEN];
    let wire = seal_blob_with_nonce(&KEY, NO_EPOCH, nonce, b"payload").unwrap();
    assert_eq!(blob_nonce(&wire), Some(nonce));
    // No header, no nonce: the caller refuses it.
    assert_eq!(blob_nonce(&[0u8; HEADER_LEN]), None);
}

/// Every byte of the header is authenticated, and one is refused before anything is decrypted.
#[test]
fn a_changed_header_is_refused() {
    let wire = seal_blob(&KEY, 3, b"secret").unwrap();
    for byte in 0..HEADER_LEN {
        let mut altered = wire.clone();
        altered[byte] ^= 1;
        assert!(
            matches!(open_blob(&KEY, &altered), Err(CryptoError::Header(_))),
            "byte {byte}"
        );
    }
    assert_eq!(
        open_blob(&[0; 32], &wire),
        Err(CryptoError::Header(HeaderError::WrongKey))
    );
}

#[test]
fn too_short_is_no_blob() {
    for bytes in [&[][..], &BLOB_MAGIC, &[0; 5]] {
        assert_eq!(
            open_blob(&KEY, bytes),
            Err(CryptoError::Header(HeaderError::NotABlob))
        );
    }
    let wire = seal_blob(&KEY, NO_EPOCH, b"").unwrap();
    assert!(matches!(
        open_blob(&KEY, &wire[..HEADER_LEN]),
        Err(CryptoError::Auth(_))
    ));
}

/// A payload held whole is bounded on both sides: nothing over the bound is sealed, and nothing
/// over it is opened, whatever its header says.
#[test]
fn a_payload_over_the_bound_is_neither_sealed_nor_opened() {
    use crate::crypto::encryption::{Spent, seal_document, seal_metadata_blob};
    use crate::crypto::keys::{Amk, AmkVersion, DocKind};

    let amk = Amk::generate();
    let id = uuid::Uuid::now_v7();
    let mut spent = Spent::new(AmkVersion(1));
    let largest = vec![7; MAX_BLOB_PLAINTEXT_LEN];
    let (wire, key) = seal_metadata_blob(&amk, &id, &largest, &mut spent).unwrap();
    assert_eq!(wire.len(), MAX_BLOB_LEN);
    assert_eq!(open_blob(&key, &wire).unwrap(), largest);

    let over = vec![7; MAX_BLOB_PLAINTEXT_LEN + 1];
    let refused = CryptoError::TooLarge {
        len: over.len(),
        limit: MAX_BLOB_PLAINTEXT_LEN,
    };
    assert_eq!(
        seal_metadata_blob(&amk, &id, &over, &mut spent).unwrap_err(),
        refused
    );
    assert_eq!(
        seal_document(&amk, AmkVersion(1), DocKind::Album, &id, &over).unwrap_err(),
        refused
    );
    assert_eq!(seal_blob(&KEY, NO_EPOCH, &over).unwrap_err(), refused);

    let mut long = seal_blob(&KEY, NO_EPOCH, b"").unwrap();
    long.resize(MAX_BLOB_LEN + 1, 0);
    assert_eq!(
        open_blob(&KEY, &long),
        Err(CryptoError::TooLarge {
            len: MAX_BLOB_LEN + 1,
            limit: MAX_BLOB_LEN
        })
    );
}

/// The independent vectors of `tests/vectors`.
#[test]
fn known_answer_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/vectors/vectors.json")).unwrap();
    for case in vectors["single_shot_blobs"].as_array().unwrap() {
        let bytes = |name: &str| hex::decode(case[name].as_str().unwrap()).unwrap();
        let key = bytes("key").try_into().unwrap();
        let sealed = seal_blob_with_nonce(
            &key,
            u32::try_from(case["key_epoch"].as_u64().unwrap()).unwrap(),
            bytes("nonce").try_into().unwrap(),
            &bytes("plaintext"),
        )
        .unwrap();
        assert_eq!(sealed, bytes("blob"));
        assert_eq!(open_blob(&key, &sealed).unwrap(), bytes("plaintext"));
    }
}
