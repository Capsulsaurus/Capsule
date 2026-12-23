use super::*;
use crate::crypto::encryption::{NO_EPOCH, encrypt_asset_vec_full};

fn root_of(leaves: &[Hash32]) -> Hash32 {
    let mut tree = ChunkRoot::default();
    for leaf in leaves {
        tree.push(*leaf);
    }
    tree.finish()
}

/// The recursive definition of RFC 9162 in an independent implementation, for every shape a tree
/// of up to 17 leaves has.
#[test]
fn roots_match_the_independent_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/vectors/vectors.json")).unwrap();
    let cases = vectors["chunk_roots"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        let leaves: Vec<Hash32> = (0..case["leaves"].as_u64().unwrap())
            .map(|i| chunk_hash(&[i as u8]))
            .collect();
        assert_eq!(root_of(&leaves).to_hex(), case["root"].as_str().unwrap());
    }
}

/// What a server derives from the bytes it holds is what the writer signed, however the bytes
/// arrive.
#[test]
fn the_list_derived_from_a_blob_makes_the_signed_root() {
    for size in [0, 1, 65_520, 65_521, 3 * 65_520, 3 * 65_520 + 5] {
        let plaintext = vec![0x3C; size];
        let (enc, blob) = encrypt_asset_vec_full(&[1; 32], NO_EPOCH, &plaintext);
        for piece in [1000, HEADER_LEN, CIPHERTEXT_CHUNK, blob.len()] {
            let mut hasher = ChunkHasher::default();
            for bytes in blob.chunks(piece) {
                hasher.update(bytes);
            }
            let leaves = hasher.finish();
            let wire: Vec<u8> = leaves.iter().flat_map(|leaf| leaf.0).collect();
            assert_eq!(wire.len() as u64, ChunkHashes::wire_len(size as u64));
            let hashes = ChunkHashes::verified(&wire, size as u64, &enc.chunk_root)
                .unwrap_or_else(|| panic!("{size} bytes in pieces of {piece}"));
            assert_eq!(hashes.count(), leaves.len());
        }
    }
}

/// The signed length fixes the number of leaves, so a list that is short, long or from another
/// file is refused whatever root it makes.
#[test]
fn a_list_for_another_length_or_file_is_refused() {
    let leaves: Vec<Hash32> = (0..4).map(|i| chunk_hash(&[i])).collect();
    let root = root_of(&leaves);
    let wire: Vec<u8> = leaves.iter().flat_map(|leaf| leaf.0).collect();
    let size = 4 * 65_520;
    let hashes = ChunkHashes::verified(&wire, size, &root).unwrap();
    assert!(hashes.admits(3, &[3]));
    assert!(!hashes.admits(2, &[3]), "at its own place only");
    assert!(!hashes.admits(4, &[3]));

    assert!(ChunkHashes::verified(&wire[..96], size, &root).is_none());
    assert!(ChunkHashes::verified(&wire[..96], 3 * 65_520, &root).is_none());
    assert!(ChunkHashes::verified(&wire, size + 1, &root).is_none());
    assert!(ChunkHashes::verified(&wire, size, &leaves[0]).is_none());
    let mut swapped = wire.clone();
    swapped.rotate_left(32);
    assert!(ChunkHashes::verified(&swapped, size, &root).is_none());
}

/// A leaf and a node are hashed apart, so the two halves of a node are not a chunk of a shorter
/// file with the same root.
#[test]
fn a_node_is_no_leaf() {
    let leaves = [chunk_hash(b"a"), chunk_hash(b"b")];
    let halves = [leaves[0].0, leaves[1].0].concat();
    assert_ne!(root_of(&leaves), root_of(&[chunk_hash(&halves)]));
}
