use super::*;
use crate::crypto::encryption::{
    HEADER_LEN, StreamId, decrypt_asset_vec, encrypt_asset_vec_full, open_blob, seal_blob,
};
use crate::crypto::hash::hash_bytes;

const KEY: [u8; 32] = [5; 32];

/// The state `bytes` are in for a reader that holds `key` and expects `blob`'s address.
fn state(blob: &[u8], bytes: &[u8], key: &[u8; 32], id: &StreamId) -> Option<Unreadable> {
    let address = if hash_bytes(bytes) == hash_bytes(blob) {
        AddressCheck::Matches
    } else {
        AddressCheck::Differs
    };
    decrypt_asset_vec(key, id, bytes)
        .err()
        .and_then(|error| Unreadable::of_stream(&error, address))
}

#[test]
fn a_file_is_in_the_state_of_the_first_test_it_fails() {
    let (meta, blob) = encrypt_asset_vec_full(&KEY, 1, b"a photo");
    let id = meta.id();
    let altered = |at: usize, value: u8| {
        let mut bytes = blob.clone();
        bytes[at] = value;
        bytes
    };
    assert_eq!(state(&blob, &blob, &KEY, &id), None);

    // These bytes are not the blob, whatever else is wrong with them. A bit is flipped because some of
    // these bytes depend on the random nonce, so any fixed value could be the one already there.
    for at in [0, 4, 30, HEADER_LEN + 1] {
        assert_eq!(
            state(&blob, &altered(at, blob[at] ^ 1), &KEY, &id),
            Some(Unreadable::Corrupt)
        );
    }

    // From here on the bytes are the ones the record names.
    let named = |bytes: &[u8], key: &[u8; 32], id: &StreamId| state(bytes, bytes, key, id);
    assert_eq!(
        named(&altered(4, 9), &KEY, &id),
        Some(Unreadable::Unsupported)
    );
    assert_eq!(
        named(&altered(0, 0), &KEY, &id),
        Some(Unreadable::BadStructure)
    );
    let other_epoch = StreamId { key_epoch: 2, ..id };
    assert_eq!(
        named(&blob, &KEY, &other_epoch),
        Some(Unreadable::BadStructure)
    );
    assert_eq!(named(&blob, &[6; 32], &id), Some(Unreadable::WrongKey));
    let last = blob.len() - 1;
    assert_eq!(
        named(&altered(last, blob[last] ^ 1), &KEY, &id),
        Some(Unreadable::SealedBad)
    );
}

#[test]
fn a_record_is_classified_alike_and_a_window_is_never_the_authors_fault() {
    let blob = seal_blob(&KEY, 1, b"a sidecar").unwrap();
    let refused = |key: &[u8; 32], bytes: &[u8], address| {
        Unreadable::of_blob(&open_blob(key, bytes).unwrap_err(), address)
    };
    assert_eq!(
        refused(&[6; 32], &blob, AddressCheck::Matches),
        Some(Unreadable::WrongKey)
    );
    let mut damaged = blob;
    *damaged.last_mut().unwrap() ^= 1;
    assert_eq!(
        refused(&KEY, &damaged, AddressCheck::Matches),
        Some(Unreadable::SealedBad)
    );
    assert_eq!(
        refused(&KEY, &damaged, AddressCheck::NotChecked),
        Some(Unreadable::Corrupt)
    );
    assert_eq!(
        refused(&KEY, b"garbage", AddressCheck::NotChecked),
        Some(Unreadable::Corrupt)
    );
    let mut over = seal_blob(&KEY, 1, b"a sidecar").unwrap();
    over.resize(crate::crypto::encryption::MAX_BLOB_LEN + 1, 0);
    assert_eq!(
        refused(&KEY, &over, AddressCheck::Matches),
        Some(Unreadable::BadStructure)
    );
    // What this build does not know is not the author's mistake, however long it is: the version,
    // the kind, and the suite are read before the length is judged.
    for at in [4, 5, 6] {
        let mut newer = over.clone();
        newer[at] = 9;
        assert_eq!(
            refused(&KEY, &newer, AddressCheck::Matches),
            Some(Unreadable::Unsupported),
            "byte {at}"
        );
    }
    assert_eq!(
        Unreadable::of_blob(&CryptoError::NonceReuse, AddressCheck::Matches),
        None
    );
}

/// A reader or a writer that fails says nothing about the blob.
#[test]
fn an_io_error_is_no_state() {
    let error = StreamError::Io(std::io::Error::other("disk full"));
    assert_eq!(Unreadable::of_stream(&error, AddressCheck::Matches), None);
    assert_eq!(
        serde_json::to_value(Unreadable::SealedBad).unwrap(),
        Unreadable::SealedBad.as_str()
    );
}
