use std::io::Cursor;

use super::*;

const KEY: [u8; 32] = [0x11; 32];
const BODY: usize = HEADER_LEN;

fn round_trip(plaintext: &[u8]) {
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, plaintext);
    assert_eq!(meta.plaintext_size, plaintext.len() as u64);
    assert_eq!(meta.chunk_size, PLAINTEXT_CHUNK as u32);
    assert_eq!(ct.len() as u64, ciphertext_len(plaintext.len() as u64));
    let back = decrypt_asset_vec(&KEY, &meta.id(), &ct).unwrap();
    assert_eq!(back, plaintext);
    // Content hash matches a fresh hash of the ciphertext.
    assert_eq!(meta.ciphertext_hash, crate::crypto::hash::hash_bytes(&ct));
}

/// Plaintext of `len` bytes whose every chunk differs, so a swapped chunk is visible.
fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Decrypt `ct` through a [`StreamDecryptor`] fed `piece`-byte slices.
fn decrypt_in_pieces(
    key: &[u8; 32],
    id: &StreamId,
    ct: &[u8],
    piece: usize,
) -> Result<Vec<u8>, StreamError> {
    let mut decryptor = StreamDecryptor::new(key, id, Vec::new());
    for slice in ct.chunks(piece.max(1)) {
        decryptor.update(slice)?;
    }
    decryptor.finish()
}

/// Stopped anywhere, a decryption goes on from the plaintext it wrote: the held chunks seal back
/// to exactly the ciphertext they came from, which only its hash says, and what is written after them completes the file.
#[test]
fn a_decryption_resumes_from_the_plaintext_it_wrote() {
    for len in [
        PLAINTEXT_CHUNK * 3 + 123,
        PLAINTEXT_CHUNK * 3,
        PLAINTEXT_CHUNK,
        10,
    ] {
        let plaintext = patterned(len);
        let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
        for written in (0..=len).step_by(PLAINTEXT_CHUNK / 2).chain([len]) {
            let held = held_plaintext(written as u64, ct.len() as u64) as usize;
            assert!(held <= written && held.is_multiple_of(PLAINTEXT_CHUNK));
            let mut decryptor = StreamDecryptor::new(&KEY, &meta.id(), Vec::new())
                .with_commitment(meta.key_commitment);
            let mut address = Sha256Hasher::new();
            let mut sealed = 0;
            for chunk in plaintext[..held].chunks(PLAINTEXT_CHUNK) {
                sealed += decryptor.take_held(chunk, &mut address).unwrap() as usize;
            }
            address.update(&ct[sealed..]);
            assert_eq!(
                address.finalize(),
                meta.ciphertext_hash,
                "{written} of {len}"
            );
            decryptor.update(&ct[sealed..]).unwrap();
            assert_eq!(
                decryptor.finish().unwrap(),
                plaintext[held..],
                "{written} of {len}"
            );
        }
    }
}

/// Held plaintext that changed on disk is refused at once by the signed chunk hashes, and a key the
/// manifest does not commit to before anything is taken. Neither decryption goes on.
#[test]
fn held_plaintext_that_is_not_the_signers_is_refused() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 2 + 7);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let mut hasher = super::super::chunks::ChunkHasher::default();
    hasher.update(&ct);
    let wire: Vec<u8> = hasher.finish().iter().flat_map(|leaf| leaf.0).collect();
    let hashes = ChunkHashes::verified(&wire, meta.plaintext_size, &meta.chunk_root).unwrap();
    let mut changed = plaintext[..PLAINTEXT_CHUNK].to_vec();
    changed[9] ^= 1;

    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_chunk_hashes(hashes);
    assert!(matches!(
        decryptor.take_held(&changed, &mut Sha256Hasher::new()),
        Err(StreamError::Chunk(0))
    ));
    assert!(decryptor.update(&ct).is_err());

    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_commitment(Hash32([7; 32]));
    assert!(matches!(
        decryptor.take_held(&plaintext[..PLAINTEXT_CHUNK], &mut Sha256Hasher::new()),
        Err(StreamError::Header(HeaderError::Disagrees(_)))
    ));
    assert!(decryptor.finish().is_err());
}

/// The last chunk is sealed under its own flag, so it is never taken as held, however much was
/// written.
#[test]
fn the_last_chunk_is_never_held() {
    let two = ciphertext_len(2 * PLAINTEXT_CHUNK as u64);
    assert_eq!(held_plaintext(u64::MAX, two), PLAINTEXT_CHUNK as u64);
    assert_eq!(held_plaintext(PLAINTEXT_CHUNK as u64 - 1, two), 0);
    assert_eq!(held_plaintext(100, ciphertext_len(100)), 0);
    assert_eq!(held_plaintext(0, 0), 0);
}

#[test]
fn round_trip_various_sizes() {
    round_trip(b""); // empty
    round_trip(b"hello"); // < 1 chunk
    round_trip(&vec![0xABu8; PLAINTEXT_CHUNK]); // exactly one chunk
    round_trip(&vec![0xCDu8; PLAINTEXT_CHUNK + 1]); // one chunk + 1
    round_trip(&vec![0x77u8; PLAINTEXT_CHUNK * 3 + 123]); // multi-chunk, partial last
}

#[test]
fn full_chunk_ciphertext_is_64_kib() {
    let (_, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &vec![0u8; PLAINTEXT_CHUNK * 2]);
    // Two full plaintext chunks → two 64 KiB ciphertext chunks.
    assert_eq!(ct.len(), BODY + CIPHERTEXT_CHUNK * 2);
}

#[test]
fn chunk_geometry() {
    assert_eq!(
        chunk_count(0),
        1,
        "an empty plaintext is one empty last chunk"
    );
    assert_eq!(chunk_count(1), 1);
    assert_eq!(chunk_count(PLAINTEXT_CHUNK as u64), 1);
    assert_eq!(chunk_count(PLAINTEXT_CHUNK as u64 + 1), 2);
    assert_eq!(ciphertext_len(0), (BODY + TAG_LEN) as u64);
    assert_eq!(
        ciphertext_len(PLAINTEXT_CHUNK as u64 * 2),
        (BODY + CIPHERTEXT_CHUNK * 2) as u64
    );
    // 4 GiB: the size the server accepts, without overflow.
    let four_gib = 4u64 << 30;
    assert_eq!(
        ciphertext_len(four_gib),
        BODY as u64 + four_gib + four_gib.div_ceil(PLAINTEXT_CHUNK as u64) * TAG_LEN as u64
    );
}

/// Known-answer vectors from an independent implementation (`tests/vectors/generate.py`, which uses
/// OpenSSL's AES-GCM and Python's hashes). They pin the format: any change to the header, the
/// derivations, the associated data, the chunk size, the nonce layout, the last flag or the chunk
/// root fails here.
#[test]
fn known_answer_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tests/vectors/vectors.json")).unwrap();
    let cases = vectors["stream_blobs"].as_array().unwrap();
    assert!(cases.len() >= 6);
    for case in cases {
        let text = |name: &str| case[name].as_str().unwrap().to_owned();
        let key: [u8; 32] = hex::decode(text("key")).unwrap().try_into().unwrap();
        let id = StreamId {
            key_epoch: u32::try_from(case["key_epoch"].as_u64().unwrap()).unwrap(),
            nonce_prefix: hex::decode(text("nonce_prefix"))
                .unwrap()
                .try_into()
                .unwrap(),
        };
        let plaintext = patterned(case["plaintext_length"].as_u64().unwrap() as usize);
        let (meta, blob) = encrypt_asset_vec_with_prefix(&key, id, &plaintext);
        assert_eq!(hex::encode(&blob[..HEADER_LEN]), text("header"));
        assert_eq!(blob.len() as u64, case["blob_length"].as_u64().unwrap());
        assert_eq!(hex::encode(&blob[blob.len() - TAG_LEN..]), text("last_tag"));
        assert_eq!(meta.ciphertext_hash.to_hex(), text("ciphertext_hash"));
        assert_eq!(meta.chunk_root.to_hex(), text("chunk_root"));
        if let Some(whole) = case.get("blob") {
            assert_eq!(hex::encode(&blob), whole.as_str().unwrap());
        }
        assert_eq!(decrypt_asset_vec(&key, &id, &blob).unwrap(), plaintext);
    }
}

#[test]
fn ranged_read_matches_sequential() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 3 + 500);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let n_chunks = (ct.len() - BODY).div_ceil(CIPHERTEXT_CHUNK);

    for i in 0..n_chunks {
        let start = BODY + i * CIPHERTEXT_CHUNK;
        let end = (start + CIPHERTEXT_CHUNK).min(ct.len());
        let is_last = i == n_chunks - 1;
        let pt = decrypt_chunk(&KEY, &meta.id(), i as u32, is_last, &ct[start..end]).unwrap();

        let p_start = i * PLAINTEXT_CHUNK;
        let p_end = (p_start + PLAINTEXT_CHUNK).min(plaintext.len());
        assert_eq!(pt, &plaintext[p_start..p_end], "chunk {i} mismatch");
    }
}

/// The tag that ends each chunk of the blob `ct`.
fn tags_of(ct: &[u8]) -> Vec<[u8; TAG_LEN]> {
    ct[BODY..]
        .chunks(CIPHERTEXT_CHUNK)
        .map(|chunk| chunk[chunk.len() - TAG_LEN..].try_into().unwrap())
        .collect()
}

/// The re-derivation an upload resumes from: every window, at every alignment, is the same
/// bytes the sequential encryption produced.
#[test]
fn ciphertext_reader_windows_match_sequential() {
    let id = StreamId {
        key_epoch: 4,
        nonce_prefix: [3; NONCE_PREFIX_LEN],
    };
    for size in [
        0,
        1,
        PLAINTEXT_CHUNK,
        PLAINTEXT_CHUNK + 1,
        PLAINTEXT_CHUNK * 3 + 17,
    ] {
        let plaintext = patterned(size);
        let (_, ct) = encrypt_asset_vec_with_prefix(&KEY, id, &plaintext);
        let tags = tags_of(&ct);
        let mut reader =
            CiphertextReader::new(&KEY, &id, Cursor::new(&plaintext), size as u64, &tags);
        assert_eq!(reader.ciphertext_size(), ct.len() as u64);

        // A tiny window re-encrypts a whole chunk per read, so it only runs on tiny inputs.
        let tiny: &[usize] = if size <= 1 { &[1, 15, HEADER_LEN] } else { &[] };
        let windows = [4093, CIPHERTEXT_CHUNK - 1, CIPHERTEXT_CHUNK, 200_000];
        for &window in tiny.iter().chain(&windows) {
            let mut offset = 0u64;
            let mut assembled = Vec::new();
            while offset < ct.len() as u64 {
                let got = reader.read_at(offset, window).unwrap();
                assert!(
                    !got.is_empty(),
                    "size {size} window {window} offset {offset}"
                );
                assembled.extend_from_slice(&got);
                offset += got.len() as u64;
            }
            assert_eq!(assembled, ct, "size {size} window {window}");
        }
        // Past the end is empty, and a window is clamped to the end.
        assert!(reader.read_at(ct.len() as u64, 10).unwrap().is_empty());
        let tail = reader.read_at(ct.len() as u64 - 3, 100).unwrap();
        assert_eq!(tail, &ct[ct.len() - 3..]);
    }
}

#[test]
fn ciphertext_reader_refuses_a_short_source() {
    let plaintext = patterned(100);
    let mut reader = CiphertextReader::new(
        &KEY,
        &StreamId::without_epoch([0; NONCE_PREFIX_LEN]),
        Cursor::new(&plaintext),
        200,
        &[],
    );
    let err = reader.read_at(0, HEADER_LEN + 50).unwrap_err();
    assert!(
        matches!(&err, StreamError::Io(io) if io.kind() == io::ErrorKind::UnexpectedEof),
        "{err:?}"
    );
}

/// W7: a window is refused, whole, when a chunk it touches seals to another tag than the recorded
/// one, or has none recorded. So the reader cannot be made to seal something new.
#[test]
fn a_window_whose_tags_are_not_the_recorded_ones_is_refused() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 2 + 9);
    let size = plaintext.len() as u64;
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let tags = tags_of(&ct);
    let mut changed = plaintext.clone();
    changed[PLAINTEXT_CHUNK + 1] ^= 1;
    let read = |source: &[u8], tags: &[[u8; TAG_LEN]], offset: usize, len| {
        CiphertextReader::new(&KEY, &meta.id(), Cursor::new(source), size, tags)
            .read_at(offset as u64, len)
    };

    let second = BODY + CIPHERTEXT_CHUNK;
    assert_eq!(read(&changed, &tags, 0, second).unwrap(), ct[..second]);
    for (source, tags, offset, len) in [
        (&changed, &tags[..], second, 1),
        (&changed, &tags[..], second - 1, 2),
        (&changed, &tags[..], 0, ct.len()),
        (&plaintext, &tags[..2], ct.len() - 1, 1),
        (&plaintext, &[], BODY, 1),
    ] {
        assert!(matches!(
            read(source, tags, offset, len),
            Err(StreamError::NotTheRecorded)
        ));
    }
}

#[test]
fn stream_decryptor_accepts_any_piece_size() {
    for size in [
        0,
        5,
        PLAINTEXT_CHUNK,
        PLAINTEXT_CHUNK * 2,
        PLAINTEXT_CHUNK * 3 + 9,
    ] {
        let plaintext = patterned(size);
        let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
        for piece in [
            1,
            17,
            CIPHERTEXT_CHUNK - 1,
            CIPHERTEXT_CHUNK,
            CIPHERTEXT_CHUNK + 1,
            1 << 20,
        ] {
            let back = decrypt_in_pieces(&KEY, &meta.id(), &ct, piece).unwrap();
            assert_eq!(back, plaintext, "size {size} piece {piece}");
        }
    }
}

#[test]
fn stream_decryptor_is_an_io_sink() {
    let plaintext = patterned(PLAINTEXT_CHUNK + 3);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let mut decryptor = StreamDecryptor::new(&KEY, &meta.id(), Vec::new());
    io::copy(&mut ct.as_slice(), &mut decryptor).unwrap();
    assert_eq!(decryptor.finish().unwrap(), plaintext);

    let mut tampered = ct.clone();
    tampered[BODY + 3] ^= 1;
    let mut decryptor = StreamDecryptor::new(&KEY, &meta.id(), Vec::new());
    let err = io::copy(&mut tampered.as_slice(), &mut decryptor).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

/// Every way of damaging a ciphertext fails both the whole-buffer and the incremental path.
fn assert_rejected(id: &StreamId, ct: &[u8], what: &str) {
    assert!(
        decrypt_asset_vec(&KEY, id, ct).is_err(),
        "{what}: decrypt_asset"
    );
    for piece in [1, 4096, CIPHERTEXT_CHUNK + 1] {
        assert!(
            decrypt_in_pieces(&KEY, id, ct, piece).is_err(),
            "{what}: StreamDecryptor, piece {piece}"
        );
    }
}

#[test]
fn tamper_in_each_chunk_is_detected() {
    let plaintext = vec![0x5Au8; PLAINTEXT_CHUNK * 2 + 10];
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);

    let mut t = ct.clone();
    t[BODY + 10] ^= 0x01;
    assert_rejected(&meta.id(), &t, "bit flip in the first chunk");

    let mut t = ct.clone();
    let last = t.len() - 1;
    t[last] ^= 0x01;
    assert_rejected(&meta.id(), &t, "bit flip in the last chunk");

    for byte in 0..BODY {
        let mut t = ct.clone();
        t[byte] ^= 0x01;
        assert_rejected(&meta.id(), &t, "bit flip in the header");
    }
}

#[test]
fn truncation_is_detected() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 3);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let id = &meta.id();

    assert_rejected(id, &[], "empty ciphertext");
    assert_rejected(
        id,
        &ct[..BODY + CIPHERTEXT_CHUNK],
        "cut at a chunk boundary",
    );
    assert_rejected(
        id,
        &ct[..BODY + CIPHERTEXT_CHUNK * 2],
        "final chunk dropped",
    );
    assert_rejected(id, &ct[..ct.len() - 1], "one byte short");
    assert_rejected(id, &ct[..BODY + CIPHERTEXT_CHUNK + 5], "cut mid-chunk");

    // Extension: an extra byte, or a whole chunk appended after the last.
    let mut longer = ct.clone();
    longer.push(0);
    assert_rejected(id, &longer, "trailing byte");
    let mut doubled = ct.clone();
    doubled.extend_from_slice(&ct[BODY..BODY + CIPHERTEXT_CHUNK]);
    assert_rejected(id, &doubled, "chunk appended after the last");
}

#[test]
fn chunk_reorder_and_drop_are_detected() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 3);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let chunk = |i: usize| &ct[BODY + i * CIPHERTEXT_CHUNK..BODY + (i + 1) * CIPHERTEXT_CHUNK];
    let head = &ct[..BODY];

    // Swap the first two chunks (reorder) — STREAM counter mismatch.
    let swapped = [head, chunk(1), chunk(0), chunk(2)].concat();
    assert_rejected(&meta.id(), &swapped, "first two chunks swapped");

    // Move the last chunk forward — last-block flag out of place.
    let moved = [head, chunk(0), chunk(2), chunk(1)].concat();
    assert_rejected(&meta.id(), &moved, "last chunk moved forward");

    // Drop a middle chunk.
    let dropped = [head, chunk(0), chunk(2)].concat();
    assert_rejected(&meta.id(), &dropped, "middle chunk dropped");

    // Duplicate a chunk in place of another.
    let duplicated = [head, chunk(0), chunk(0), chunk(2)].concat();
    assert_rejected(&meta.id(), &duplicated, "chunk duplicated");
}

/// A chunk lifted from another file — even one under the same key at the same index — does not
/// open, because the nonce prefix differs per encryption.
#[test]
fn segment_swap_between_files_is_detected() {
    let a = patterned(PLAINTEXT_CHUNK * 2);
    let b: Vec<u8> = a.iter().map(|x| x ^ 0xff).collect();
    let (ma, ca) =
        encrypt_asset_vec_with_prefix(&KEY, StreamId::without_epoch([1; NONCE_PREFIX_LEN]), &a);
    let (_, cb) =
        encrypt_asset_vec_with_prefix(&KEY, StreamId::without_epoch([2; NONCE_PREFIX_LEN]), &b);

    let spliced = [
        &ca[..BODY],
        &cb[BODY..BODY + CIPHERTEXT_CHUNK],
        &ca[BODY + CIPHERTEXT_CHUNK..],
    ]
    .concat();
    assert_rejected(&ma.id(), &spliced, "first chunk from another file");
    let spliced = [
        &ca[..BODY + CIPHERTEXT_CHUNK],
        &cb[BODY + CIPHERTEXT_CHUNK..],
    ]
    .concat();
    assert_rejected(&ma.id(), &spliced, "last chunk from another file");
}

/// The last-block flag is authenticated: a non-final chunk does not open as final, nor the final
/// one as non-final.
#[test]
fn last_flag_toggle_is_detected() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 2);
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    let id = &meta.id();
    assert!(decrypt_chunk(&KEY, id, 0, true, &ct[BODY..BODY + CIPHERTEXT_CHUNK]).is_err());
    assert!(decrypt_chunk(&KEY, id, 1, false, &ct[BODY + CIPHERTEXT_CHUNK..]).is_err());
    assert!(decrypt_chunk(&KEY, id, 0, false, &ct[BODY..BODY + CIPHERTEXT_CHUNK]).is_ok());
    assert!(decrypt_chunk(&KEY, id, 1, true, &ct[BODY + CIPHERTEXT_CHUNK..]).is_ok());
}

#[test]
fn stream_decryptor_stays_failed() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 3);
    let (meta, mut ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, &plaintext);
    ct[BODY] ^= 1;
    let mut decryptor = StreamDecryptor::new(&KEY, &meta.id(), Vec::new());
    let split = BODY + CIPHERTEXT_CHUNK + 1;
    assert!(decryptor.update(&ct[..split]).is_err());
    assert!(decryptor.update(&ct[split..]).is_err());
    assert!(decryptor.update(&[]).is_err(), "even an empty write");
    assert!(decryptor.finish().is_err());
}

#[test]
fn wrong_key_or_prefix_is_rejected() {
    let (meta, ct) = encrypt_asset_vec_full(&KEY, NO_EPOCH, b"secret bytes");
    assert!(decrypt_asset_vec(&[0x22; 32], &meta.id(), &ct).is_err());
    let mut other = meta.id();
    other.nonce_prefix[0] ^= 0xff;
    assert!(decrypt_asset_vec(&KEY, &other, &ct).is_err());
}

#[test]
fn distinct_files_get_distinct_prefixes() {
    let a = encrypt_asset_vec_full(&KEY, NO_EPOCH, b"x").0;
    let b = encrypt_asset_vec_full(&KEY, NO_EPOCH, b"x").0;
    assert_ne!(a.nonce_prefix, b.nonce_prefix);
}

#[test]
fn fixed_prefix_regenerates_identical_ciphertext() {
    // The client stores plaintext; re-encrypting with the manifest's recorded prefix
    // reproduces the exact ciphertext (and hash) for backup/upload.
    let id = StreamId::without_epoch([9; NONCE_PREFIX_LEN]);
    let plaintext = b"regenerable bytes";
    let (m1, c1) = encrypt_asset_vec_with_prefix(&KEY, id, plaintext);
    let (m2, c2) = encrypt_asset_vec_with_prefix(&KEY, id, plaintext);
    assert_eq!(c1, c2);
    assert_eq!(m1.ciphertext_hash, m2.ciphertext_hash);
    assert_eq!(m1.id(), id);
    assert_eq!(decrypt_asset_vec(&KEY, &id, &c1).unwrap(), plaintext);
}

/// The reader yields what [`decrypt_asset`] writes, at every size around a chunk boundary and
/// whatever the reads ask for.
#[test]
fn plaintext_reader_yields_the_plaintext() {
    let key = [7; 32];
    for len in [
        0,
        1,
        PLAINTEXT_CHUNK - 1,
        PLAINTEXT_CHUNK,
        PLAINTEXT_CHUNK + 1,
        3 * PLAINTEXT_CHUNK,
    ] {
        let plaintext: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let (meta, ciphertext) = encrypt_asset_vec_full(&key, NO_EPOCH, &plaintext);
        for piece in [7_000, PLAINTEXT_CHUNK * 4] {
            let mut reader = PlaintextReader::new(&key, &meta.id(), ciphertext.as_slice());
            let mut got = Vec::new();
            let mut buf = vec![0; piece];
            loop {
                match reader.read(&mut buf).unwrap() {
                    0 => break,
                    n => got.extend_from_slice(&buf[..n]),
                }
            }
            assert_eq!(got, plaintext, "{len} bytes in pieces of {piece}");
        }
    }
}

/// Damage and truncation, at a chunk boundary included, are errors and never an early end, and a
/// failed reader stays failed.
#[test]
fn plaintext_reader_never_ends_early_on_a_failure() {
    let key = [7; 32];
    let (meta, ciphertext) =
        encrypt_asset_vec_full(&key, NO_EPOCH, &vec![0x5A; 3 * PLAINTEXT_CHUNK]);
    let mut flipped = ciphertext.clone();
    flipped[BODY + CIPHERTEXT_CHUNK + 5] ^= 1;
    let cuts = [
        0,
        10,
        BODY,
        BODY + CIPHERTEXT_CHUNK,
        BODY + 2 * CIPHERTEXT_CHUNK,
        ciphertext.len() - 1,
    ];
    for damaged in cuts
        .iter()
        .map(|cut| &ciphertext[..*cut])
        .chain([flipped.as_slice()])
    {
        let mut reader = PlaintextReader::new(&key, &meta.id(), damaged);
        for _ in 0..2 {
            let error = io::copy(&mut reader, &mut io::sink()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }
}

/// A blob names its key: another key is told apart from damage, and nothing is decrypted under it.
#[test]
fn another_key_epoch_or_commitment_is_told_apart_from_damage() {
    let (meta, blob) = encrypt_asset_vec_full(&KEY, 7, b"photo");
    let refused = |key: &[u8; 32], id: &StreamId| match decrypt_asset_vec(key, id, &blob) {
        Err(StreamError::Header(error)) => error,
        other => panic!("{other:?}"),
    };
    assert_eq!(refused(&[0x22; 32], &meta.id()), HeaderError::WrongKey);
    let other_epoch = StreamId {
        key_epoch: 8,
        ..meta.id()
    };
    assert_eq!(
        refused(&KEY, &other_epoch),
        HeaderError::Disagrees("key epoch")
    );

    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_commitment(Hash32([0; 32]));
    assert!(matches!(
        decryptor.update(&blob),
        Err(StreamError::Header(HeaderError::Disagrees(
            "key commitment"
        )))
    ));
    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_commitment(meta.key_commitment);
    decryptor.update(&blob).unwrap();
    assert_eq!(decryptor.finish().unwrap(), b"photo");
}

/// Every member holds the file key, so a member can seal another file under the very values the
/// manifest records. Its tags verify. Held to the signed chunk hashes, none of it is opened.
#[test]
fn a_member_cannot_substitute_a_chunk_under_the_signed_root() {
    let plaintext = patterned(PLAINTEXT_CHUNK * 2 + 9);
    let (meta, blob) = encrypt_asset_vec_full(&KEY, 1, &plaintext);
    let hashes = |blob: &[u8]| {
        let mut hasher = super::super::chunks::ChunkHasher::default();
        hasher.update(blob);
        let leaves: Vec<u8> = hasher.finish().iter().flat_map(|leaf| leaf.0).collect();
        ChunkHashes::verified(&leaves, plaintext.len() as u64, &meta.chunk_root)
    };
    let signed = hashes(&blob).expect("the blob's own chunk hashes make the signed root");

    let mut crafted = plaintext.clone();
    crafted[PLAINTEXT_CHUNK + 1] ^= 1;
    let (_, forged) = encrypt_asset_vec_with_prefix(&KEY, meta.id(), &crafted);
    assert_eq!(
        decrypt_asset_vec(&KEY, &meta.id(), &forged).unwrap(),
        crafted,
        "its tags verify"
    );
    assert!(
        hashes(&forged).is_none(),
        "and its list is not the signed one"
    );

    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_chunk_hashes(signed.clone());
    assert!(matches!(
        decryptor.update(&forged).and_then(|()| decryptor.finish()),
        Err(StreamError::Chunk(1))
    ));

    // Cut at a chunk boundary, the last chunk there is another than the last one signed.
    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_chunk_hashes(signed.clone());
    decryptor
        .update(&blob[..BODY + CIPHERTEXT_CHUNK * 2])
        .unwrap();
    assert!(matches!(decryptor.finish(), Err(StreamError::Chunk(1))));

    let mut decryptor =
        StreamDecryptor::new(&KEY, &meta.id(), Vec::new()).with_chunk_hashes(signed);
    decryptor.update(&blob).unwrap();
    assert_eq!(decryptor.finish().unwrap(), plaintext);
}

/// W1: a chunk that does not open to its plaintext stops the write before it is written, whichever
/// chunk it is and whether the tag, the text or the length is wrong.
#[test]
fn a_chunk_that_does_not_open_stops_the_write() {
    let plaintext = vec![0x5A; 2 * PLAINTEXT_CHUNK + 3];
    let id = StreamId::without_epoch([4; NONCE_PREFIX_LEN]);
    let faults: [fn(&mut Vec<u8>); 3] = [
        |sealed| sealed[0] ^= 1,
        |sealed| *sealed.last_mut().unwrap() ^= 1,
        |sealed| sealed.truncate(sealed.len() - 1),
    ];
    for bad in 0..3 {
        for fault in faults {
            let mut out = Vec::new();
            let failed = seal_with_fault(&KEY, id, &plaintext[..], &mut out, |index, sealed| {
                if index == bad {
                    fault(sealed);
                }
            });
            assert!(matches!(failed, Err(StreamError::SealedBad(at)) if at == bad));
            assert_eq!(out.len(), HEADER_LEN + bad as usize * CIPHERTEXT_CHUNK);
        }
    }
    let (sealed, opened) = seal_stream(&KEY, id, &plaintext[..], io::sink()).unwrap();
    assert_eq!(opened, crate::crypto::hash::hash_bytes(&plaintext));
    assert_eq!(sealed.plaintext_size, plaintext.len() as u64);
}

/// A re-derivation yields the recorded bytes or an error: it cannot seal anything new.
#[test]
fn a_rederivation_that_is_not_the_recorded_file_is_refused() {
    let (meta, file) = encrypt_asset_vec_full(&KEY, 1, b"the photo");
    let recorded = meta.ciphertext_hash;
    assert_eq!(
        rederive_asset_vec(&KEY, meta.id(), &recorded, b"the photo").unwrap(),
        file
    );
    assert!(matches!(
        rederive_asset_vec(&KEY, meta.id(), &recorded, b"the phot0"),
        Err(StreamError::NotTheRecorded)
    ));
}
