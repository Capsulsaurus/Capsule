use super::*;

const KEY: [u8; 32] = [0x42; 32];

fn header() -> BlobHeader {
    BlobHeader::stream(&KEY, 0x0102_0304, &[9; NONCE_PREFIX_LEN])
}

#[test]
fn a_header_reads_back_what_was_written() {
    let bytes = header().to_bytes();
    assert_eq!(bytes[..4], BLOB_MAGIC);
    assert_eq!(bytes[4..12], [1, 1, 0, 1, 1, 2, 3, 4]);
    assert_eq!(bytes[12..24], [9, 9, 9, 9, 9, 9, 9, 0, 0, 0, 0, 0]);
    assert_eq!(BlobHeader::parse(&bytes), Ok(header()));
}

/// The first test that fails decides, so that a newer format is never called damage.
#[test]
fn each_field_is_refused_as_what_it_is() {
    let with = |at: usize, value: u8| {
        let mut bytes = header().to_bytes();
        bytes[at] = value;
        BlobHeader::parse(&bytes)
    };
    let unsupported = |field, value| Err(HeaderError::Unsupported { field, value });
    assert_eq!(with(0, 0), Err(HeaderError::NotABlob));
    assert_eq!(with(4, 2), unsupported("format version", 2));
    assert_eq!(with(5, 3), unsupported("kind", 3));
    assert_eq!(with(7, 9), unsupported("crypto suite", 9));
    for reserved in 19..24 {
        assert_eq!(
            with(reserved, 1),
            Err(HeaderError::Disagrees("reserved nonce bytes"))
        );
    }
    assert_eq!(
        BlobHeader::parse(&header().to_bytes()[..HEADER_LEN - 1]),
        Err(HeaderError::NotABlob)
    );
}

/// The commitment depends on the key and on every field before it.
#[test]
fn the_commitment_binds_the_key_and_the_whole_salt() {
    let base = header().commitment;
    let prefix = [9; NONCE_PREFIX_LEN];
    let mut other_prefix = prefix;
    other_prefix[6] ^= 1;
    let epoch = 0x0102_0304;
    let single = BlobHeader::new(BlobKind::SingleShot, &KEY, epoch, header().nonce);
    for other in [
        BlobHeader::stream(&[0x43; 32], epoch, &prefix),
        BlobHeader::stream(&KEY, epoch + 1, &prefix),
        BlobHeader::stream(&KEY, epoch, &other_prefix),
        single,
    ] {
        assert_ne!(other.commitment, base);
    }
    assert!(header().cipher(&KEY).is_ok());
    assert_eq!(
        header().cipher(&[0x43; 32]).err(),
        Some(HeaderError::WrongKey)
    );
}

#[test]
fn a_manifest_that_describes_another_header_is_named() {
    let described = DescribedBlob {
        kind: BlobKind::Stream,
        suite: CRYPTO_SUITE_ID,
        key_epoch: 0x0102_0304,
        nonce_prefix: Some([9; NONCE_PREFIX_LEN]),
        commitment: header().commitment,
    };
    assert_eq!(header().agrees(&described), Ok(()));
    let cases = [
        (
            "kind",
            DescribedBlob {
                kind: BlobKind::SingleShot,
                ..described
            },
        ),
        (
            "crypto suite",
            DescribedBlob {
                suite: 7,
                ..described
            },
        ),
        (
            "key epoch",
            DescribedBlob {
                key_epoch: NO_EPOCH,
                ..described
            },
        ),
        (
            "nonce prefix",
            DescribedBlob {
                nonce_prefix: Some([8; NONCE_PREFIX_LEN]),
                ..described
            },
        ),
        (
            "key commitment",
            DescribedBlob {
                commitment: Hash32([0; 32]),
                ..described
            },
        ),
    ];
    for (field, other) in cases {
        assert_eq!(header().agrees(&other), Err(HeaderError::Disagrees(field)));
    }
}

/// AES-GCM alone does not commit to its key: one ciphertext can be built that opens under two. The
/// header names one key, and the AEAD is never reached under the other.
#[test]
fn no_header_is_opened_under_two_keys() {
    let keys = [[1u8; 32], [2; 32]];
    for named in keys {
        let header = BlobHeader::new(BlobKind::SingleShot, &named, 1, [7; NONCE_LEN]);
        for key in keys {
            assert_eq!(header.cipher(&key).is_ok(), key == named);
        }
    }
}
