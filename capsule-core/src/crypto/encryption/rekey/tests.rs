use super::*;
use crate::crypto::encryption::{
    PLAINTEXT_CHUNK, blob_commitment, blob_nonce, decrypt_asset_vec, encrypt_asset_vec_with_prefix,
};

const EPOCH: AmkVersion = AmkVersion(1);

/// The doc's rewrite re-roll case: a same-`file_id`, same-epoch `replace` of byte-identical
/// plaintext produces a different key AND nonce, so no `(key, nonce)` pair repeats — and
/// each version still round-trips under its own derived key + nonce.
#[test]
fn asset_replace_rerolls_key_and_nonce() {
    let amk = Amk::from_bytes([0x21; 32]);
    let file_id = Uuid::from_u128(0xF11E);
    let plaintext = b"identical plaintext across a same-epoch replace";

    let mut spent = Spent::new(EPOCH);
    let (e1, c1, k1) = encrypt_asset_rekey(&amk, &file_id, plaintext, &mut spent).unwrap();
    let (e2, c2, k2) = encrypt_asset_rekey(&amk, &file_id, plaintext, &mut spent).unwrap();

    assert_ne!(e1.nonce_prefix, e2.nonce_prefix, "a fresh nonce prefix");
    assert_ne!(
        k1, k2,
        "the folded salt re-rolls the key, not merely the nonce"
    );
    assert_ne!(c1, c2, "different key + nonce → different ciphertext");

    assert_eq!(decrypt_asset_vec(&k1, &e1.id(), &c1).unwrap(), plaintext);
    assert_eq!(decrypt_asset_vec(&k2, &e2.id(), &c2).unwrap(), plaintext);
}

/// A draw is refused exactly when its key and nonce are ones the id has had: whatever wrote them,
/// however long ago, and those of this run too. The same prefix under another epoch's key is
/// another pair.
#[test]
fn a_spent_prefix_is_drawn_again_and_never_used() {
    let amk = Amk::from_bytes([0x21; 32]);
    let file_id = Uuid::from_u128(1);
    let prefix = |n: u8| [n; NONCE_PREFIX_LEN];
    let commitment = |n: u8| {
        let key = amk.derive_file_key(&file_id, &prefix(n));
        BlobHeader::stream(&key, EPOCH.0, &prefix(n)).commitment
    };
    let mut spent = Spent::new(EPOCH);
    spent.add(EPOCH, commitment(1));
    spent.add(EPOCH, commitment(2));

    let mut draws = [1, 2, 3, 3, 4].into_iter().map(prefix);
    let mut draw = || spent.draw_file(&amk, &file_id, || draws.next().unwrap());
    assert_eq!(draw().unwrap().1.nonce_prefix, prefix(3));
    assert_eq!(draw().unwrap().1.nonce_prefix, prefix(4));
    assert_eq!(
        spent.draw_file(&amk, &file_id, || prefix(1)),
        Err(CryptoError::NonceReuse),
        "a source that only repeats itself is broken"
    );

    let mut elsewhere = Spent::new(AmkVersion(2));
    elsewhere.add(EPOCH, commitment(1));
    assert!(elsewhere.draw_file(&amk, &file_id, || prefix(1)).is_ok());
}

/// The bound counts sealings under the key in use, once each, and refuses the next one before
/// anything is read.
#[test]
fn an_id_is_sealed_only_so_often_under_one_key() {
    struct Unread;
    impl Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("the refusal comes before any plaintext is read")
        }
    }
    let amk = Amk::from_bytes([0x44; 32]);
    let id = Uuid::from_u128(2);
    let commitment = |n: usize| crate::crypto::hash::hash_bytes(&n.to_be_bytes());
    let mut spent = Spent::new(EPOCH);
    for n in 0..MAX_FILE_SEALS - 1 {
        spent.add(EPOCH, commitment(n));
        spent.add(EPOCH, commitment(n));
        spent.add(AmkVersion(0), commitment(n + MAX_FILE_SEALS));
    }
    encrypt_asset_rekey(&amk, &id, b"the last one", &mut spent).unwrap();
    let refused = encrypt_asset_rekey_stream(&amk, &id, Unread, std::io::sink(), &mut spent);
    let bound = CryptoError::SealBound {
        seals: MAX_FILE_SEALS,
    };
    assert!(matches!(refused, Err(RekeyStreamError::Crypto(error)) if error == bound));

    // The same history leaves room for metadata, and none at metadata's own bound.
    seal_metadata_blob(&amk, &id, b"x", &mut spent).unwrap();
    spent.seals = MAX_METADATA_SEALS;
    assert_eq!(
        seal_metadata_blob(&amk, &id, b"x", &mut spent),
        Err(CryptoError::SealBound {
            seals: MAX_METADATA_SEALS
        })
    );
}

/// The streaming writer's bytes are a function of the key and the values it records, on either
/// side of a chunk boundary and for the empty file, and it reports what they open to.
#[test]
fn the_streaming_writer_reports_what_it_sealed() {
    let amk = Amk::from_bytes([0x44; 32]);
    let file_id = Uuid::from_u128(0x5EED);
    for len in [
        0,
        1,
        PLAINTEXT_CHUNK - 1,
        PLAINTEXT_CHUNK,
        2 * PLAINTEXT_CHUNK + 17,
    ] {
        let plaintext: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut streamed = Vec::new();
        let mut spent = Spent::new(EPOCH);
        let sealed =
            encrypt_asset_rekey_stream(&amk, &file_id, &plaintext[..], &mut streamed, &mut spent)
                .unwrap();
        let again =
            encrypt_asset_vec_with_prefix(&sealed.file_key, sealed.encryption.id(), &plaintext);
        assert_eq!((sealed.encryption, streamed), again, "{len} bytes");
        assert_eq!(sealed.opened, crate::crypto::hash::hash_bytes(&plaintext));
    }
}

/// A reader that fails mid-stream is an I/O error from the streaming writer, not a panic and
/// not a short ciphertext reported as success.
#[test]
fn streaming_writer_reports_a_failing_reader() {
    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk went away"))
        }
    }
    let amk = Amk::from_bytes([0x44; 32]);
    let failed = encrypt_asset_rekey_stream(
        &amk,
        &Uuid::from_u128(3),
        Failing,
        std::io::sink(),
        &mut Spent::new(EPOCH),
    );
    assert!(matches!(
        failed,
        Err(RekeyStreamError::Stream(StreamError::Io(_)))
    ));
}

/// The companion re-roll case: a `metadata-update` re-seals under the constant `blob_id`
/// and the key and nonce both change.
#[test]
fn metadata_update_rerolls_key_and_nonce() {
    let amk = Amk::from_bytes([0x33; 32]);
    let blob_id = Uuid::from_u128(0xB10B);
    let cbor = b"deterministic sidecar CBOR bytes";

    let mut spent = Spent::new(EPOCH);
    let (w1, bk1) = seal_metadata_blob(&amk, &blob_id, cbor, &mut spent).unwrap();
    let n1 = blob_nonce(&w1).unwrap();
    let (w2, bk2) = seal_metadata_blob(&amk, &blob_id, cbor, &mut spent).unwrap();
    assert!(spent.commitments.contains(&blob_commitment(&w1).unwrap()));
    assert!(spent.commitments.contains(&blob_commitment(&w2).unwrap()));
    let n2 = blob_nonce(&w2).unwrap();

    assert_ne!(n1, n2, "a fresh blob nonce");
    assert_ne!(bk1, bk2, "the folded salt re-rolls the blob key");
    assert_ne!(w1, w2, "different key + nonce → different blob bytes");

    assert_eq!(open_blob(&bk1, &w1).unwrap(), cbor);
    assert_eq!(open_blob(&bk2, &w2).unwrap(), cbor);
}
