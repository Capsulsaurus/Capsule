use super::*;

// NIST FIPS 180-2 / RFC 6234 known-answer vectors.
const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
// SHA-256 of one million 'a' characters.
const MILLION_A: &str = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";

#[test]
fn kat_abc() {
    assert_eq!(hash_bytes(b"abc").to_hex(), ABC);
}

#[test]
fn kat_empty() {
    assert_eq!(hash_bytes(b"").to_hex(), EMPTY);
}

#[test]
fn kat_million_a() {
    let data = vec![b'a'; 1_000_000];
    assert_eq!(hash_bytes(&data).to_hex(), MILLION_A);
}

#[test]
fn chunked_equals_one_shot() {
    let data = vec![0xABu8; 65_520 * 3 + 17];
    let one_shot = hash_bytes(&data);

    // Feed in irregular pieces to prove order/chunking does not affect the digest.
    let mut h = Sha256Hasher::new();
    for chunk in data.chunks(65_520) {
        h.update(chunk);
    }
    assert_eq!(h.finalize(), one_shot);

    // And via the reader path.
    assert_eq!(hash_reader(&data[..]).unwrap(), one_shot);
}

#[test]
fn hex_round_trip() {
    let h = hash_bytes(b"capsule");
    let parsed = Hash32::from_hex(&h.to_hex()).unwrap();
    assert_eq!(h, parsed);
    assert_eq!(parsed.as_bytes(), h.as_bytes());
}

#[test]
fn from_hex_rejects_bad_length() {
    assert_eq!(Hash32::from_hex("dead"), Err(FromHexError));
    assert_eq!(
        Hash32::from_hex("zz".repeat(32).as_str()),
        Err(FromHexError)
    );
}

#[test]
fn serde_emits_cbor_byte_string() {
    // Major type 2 (byte string) of length 32 has initial byte 0x58 0x20.
    let h = hash_bytes(b"abc");
    let mut buf = Vec::new();
    ciborium::ser::into_writer(&h, &mut buf).unwrap();
    assert_eq!(buf[0], 0x58, "expected CBOR byte-string major type");
    assert_eq!(buf[1], 0x20, "expected length 32");
    assert_eq!(&buf[2..], h.as_bytes());

    let decoded: Hash32 = ciborium::de::from_reader(buf.as_slice()).unwrap();
    assert_eq!(decoded, h);
}

/// The digests of Python's hashlib, around the block and padding boundaries.
#[test]
fn digests_match_the_independent_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/vectors/vectors.json")).unwrap();
    for case in vectors["sha256"].as_array().unwrap() {
        let length = usize::try_from(case["length"].as_u64().unwrap()).unwrap();
        let bytes: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        let expected = case["sha256"].as_str().unwrap();
        assert_eq!(hash_bytes(&bytes).to_hex(), expected, "{length} bytes");
        assert_eq!(hash_reader(&bytes[..]).unwrap().to_hex(), expected);
    }
}

/// A reader that returns whatever sizes it is told, as a socket or a slow disk does.
struct Dribble<'a> {
    left: &'a [u8],
    sizes: std::iter::Cycle<std::vec::IntoIter<usize>>,
}

impl Read for Dribble<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self
            .sizes
            .next()
            .unwrap()
            .min(self.left.len())
            .min(buf.len());
        let (now, later) = self.left.split_at(size);
        buf[..size].copy_from_slice(now);
        self.left = later;
        Ok(size)
    }
}

proptest::proptest! {
    /// T2 of the risk register: every way the core hashes agrees with `ring`, whose SHA-256 is not
    /// the one the core uses, whatever the bytes and wherever they are cut. That includes the
    /// address an encryptor computes while it seals, and the digest of what it opened again.
    #[test]
    fn every_hashing_path_agrees_with_another_implementation(
        seed in proptest::collection::vec(proptest::num::u8::ANY, 1..200),
        length in 0_usize..200_000,
        sizes in proptest::collection::vec(1_usize..70_000, 1..8),
    ) {
        use crate::crypto::encryption::{StreamId, seal_stream};

        let bytes: Vec<u8> = seed.iter().copied().cycle().take(length).collect();
        let independent = |bytes: &[u8]| {
            let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
            hex::encode(digest)
        };
        let dribble = || Dribble { left: &bytes, sizes: sizes.clone().into_iter().cycle() };
        let expected = independent(&bytes);
        proptest::prop_assert_eq!(hash_bytes(&bytes).to_hex(), &expected[..]);
        proptest::prop_assert_eq!(hash_reader(dribble()).unwrap().to_hex(), &expected[..]);

        let mut incremental = Sha256Hasher::new();
        let mut left = &bytes[..];
        for size in sizes.iter().copied().cycle() {
            if left.is_empty() {
                break;
            }
            let (now, later) = left.split_at(size.min(left.len()));
            incremental.update(now);
            left = later;
        }
        proptest::prop_assert_eq!(incremental.finalize().to_hex(), &expected[..]);

        let mut blob = Vec::new();
        let id = StreamId::without_epoch([7; 7]);
        let (sealed, opened) = seal_stream(&[1; 32], id, dribble(), &mut blob).unwrap();
        proptest::prop_assert_eq!(sealed.ciphertext_hash.to_hex(), independent(&blob));
        proptest::prop_assert_eq!(opened.to_hex(), &expected[..]);
    }
}
