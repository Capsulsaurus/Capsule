use super::*;
use crate::crypto::primitives::Argon2Params;

/// Tiny Argon2id parameters keep the passphrase-wrap tests fast.
fn fast() -> Argon2Params {
    Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

fn sample_material() -> ScopeMaterial {
    ScopeMaterial {
        kind: ScopeKind::Asset,
        file_keys: BTreeMap::from([(Uuid::now_v7(), ByteArray::new([0x42; 32]))]),
    }
}

/// The acceptance / doc "Opaque-id entropy (unit)": generated opaque ids are
/// 128-bit CSPRNG values, never structured; a generator producing shorter or
/// guessable/sequential ids fails.
#[test]
fn opaque_id_entropy() {
    // A full 128 bits — not a shorter identifier.
    assert_eq!(OPAQUE_ID_LEN, 16, "opaque id must be a full 128 bits");
    assert_eq!(generate_opaque_id().len(), 16);

    // Draw a batch: all distinct (no collisions), and — unlike a UUIDv7 — carrying no
    // monotonic timestamp prefix. A structured/sequential generator would fail both.
    let ids: Vec<[u8; OPAQUE_ID_LEN]> = (0..256).map(|_| generate_opaque_id()).collect();
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            assert_ne!(ids[i], ids[j], "two CSPRNG opaque ids must never collide");
        }
    }
    // No UUIDv7 version/variant structure: the version nibble (byte 6 high nibble) and
    // variant bits (byte 8) are not pinned to 0x7_ / 0b10 as a v7 generator forces.
    assert!(
        ids.iter().any(|id| (id[6] >> 4) != 0x7),
        "opaque ids must not all carry the UUIDv7 version nibble"
    );
    assert!(
        ids.iter().any(|id| (id[8] & 0xc0) != 0x80),
        "opaque ids must not all carry the UUID variant bits"
    );
    // Not sequential: the leading 48 bits (a v7 timestamp field) are not monotonic.
    let high48 =
        |id: &[u8; OPAQUE_ID_LEN]| id[..6].iter().fold(0u64, |acc, &b| (acc << 8) | b as u64);
    assert!(
        ids.windows(2).any(|w| high48(&w[0]) >= high48(&w[1])),
        "opaque ids must not be time-ordered/sequential like a UUIDv7"
    );
}

/// The acceptance / doc "Passphrase unwrap locality (unit)": with a passphrase set,
/// the server-held material is the **wrapped** form and unwraps **client-side** via the
/// password-based KDF; the passphrase itself never appears in any wire-bound structure.
#[test]
fn passphrase_unwrap_is_client_side() {
    const PASSPHRASE: &str = "correct horse battery staple";
    let material = sample_material();
    let fragment = rng::random_array::<LINK_SECRET_LEN>();
    let opaque_id = generate_opaque_id();

    let wrapped =
        encapsulate_scope(&material, &fragment, &opaque_id, Some(PASSPHRASE), fast()).unwrap();

    // The server holds only the wrapped form — an Argon2id passphrase layer.
    let WrappedScope::Passphrase { wrapped: inner } = &wrapped else {
        panic!("a passphrase-protected link must yield the wrapped form");
    };
    // Argon2id really ran (self-describing cost params recorded in-band).
    assert_eq!(inner.mem_kib, fast().mem_kib);
    assert_eq!(inner.t_cost, fast().t_cost);

    // The passphrase never appears in any wire-bound byte of the server-held material.
    let pw = PASSPHRASE.as_bytes();
    let contains = |h: &[u8]| h.windows(pw.len()).any(|w| w == pw);
    assert!(
        !contains(&inner.ciphertext),
        "passphrase must not be in ciphertext"
    );
    assert!(!contains(&inner.salt), "passphrase must not be in the salt");
    assert!(
        !contains(&inner.nonce),
        "passphrase must not be in the nonce"
    );

    // Client-side unwrap with the passphrase + fragment recovers the exact material.
    let opened = open_scope(&wrapped, &opaque_id, &fragment, Some(PASSPHRASE)).unwrap();
    assert_eq!(opened, material);

    // A wrong passphrase is rejected client-side (the Argon2id backstop) ...
    assert_eq!(
        open_scope(&wrapped, &opaque_id, &fragment, Some("wrong")),
        Err(SharingError::WrongPassphrase),
    );
    // ... and opening a passphrase link with no passphrase is refused, not silently served.
    assert_eq!(
        open_scope(&wrapped, &opaque_id, &fragment, None),
        Err(SharingError::PassphraseRequired),
    );
}

/// The server holds the wrapped scope and so chooses the cost it declares. One no issuer uses is
/// reported as itself: the passphrase was not tried, so it was not wrong.
#[test]
fn a_scope_of_a_refused_cost_is_not_reported_as_a_wrong_passphrase() {
    let fragment = [0xA1; LINK_SECRET_LEN];
    let opaque_id = [0x5E; OPAQUE_ID_LEN];
    let mut wrapped = encapsulate_scope(
        &sample_material(),
        &fragment,
        &opaque_id,
        Some("right"),
        fast(),
    )
    .unwrap();
    let WrappedScope::Passphrase { wrapped: inner } = &mut wrapped else {
        panic!("a passphrase-protected link must yield the wrapped form");
    };
    inner.mem_kib = u32::MAX;
    assert_eq!(
        open_scope(&wrapped, &opaque_id, &fragment, Some("right")),
        Err(SharingError::PassphraseCost),
    );
}

/// The unprotected path: the scope material round-trips under the fragment secret
/// alone, and the encapsulation is bound to its opaque id.
#[test]
fn link_only_round_trip_is_bound_to_opaque_id() {
    let material = ScopeMaterial {
        kind: ScopeKind::Album,
        file_keys: BTreeMap::from([
            (Uuid::now_v7(), ByteArray::new([1; 32])),
            (Uuid::now_v7(), ByteArray::new([2; 32])),
        ]),
    };
    let fragment = rng::random_array::<LINK_SECRET_LEN>();
    let opaque_id = generate_opaque_id();
    let wrapped = encapsulate_scope(&material, &fragment, &opaque_id, None, fast()).unwrap();
    assert!(!wrapped.is_passphrase_protected());

    // Correct fragment + opaque id → recovers the material.
    assert_eq!(
        open_scope(&wrapped, &opaque_id, &fragment, None).unwrap(),
        material,
    );
    // A different opaque id (the HKDF salt) does not open it.
    assert!(open_scope(&wrapped, &generate_opaque_id(), &fragment, None).is_err());
    // A different fragment secret does not open it.
    let other = rng::random_array::<LINK_SECRET_LEN>();
    assert!(open_scope(&wrapped, &opaque_id, &other, None).is_err());
    // Nor does it open with any bit of the envelope changed, its suite included (#1410).
    let WrappedScope::LinkOnly { blob } = &wrapped else {
        panic!("a link without a passphrase has one layer");
    };
    for at in 0..blob.len() {
        let mut blob = blob.clone();
        blob[at] ^= 1;
        let altered = WrappedScope::LinkOnly { blob };
        assert!(
            open_scope(&altered, &opaque_id, &fragment, None).is_err(),
            "byte {at} is authenticated"
        );
    }
}

/// #1365: the material names the assets it covers and holds no key for any other.
#[test]
fn scope_material_has_a_key_only_for_what_it_covers() {
    let material = sample_material();
    let covered = *material.file_keys.keys().next().unwrap();
    assert_eq!(*material.file_key(&covered).unwrap(), [0x42; 32]);
    assert_eq!(
        material.file_key(&Uuid::now_v7()),
        Err(SharingError::ScopeUnavailable)
    );
    let printed = format!("{material:?}");
    assert!(printed.contains(&covered.to_string()), "{printed}");
    assert!(
        !printed.contains("66, 66"),
        "no key byte is printed: {printed}"
    );
}

/// The fragment is the secret and the signer's hash, and anything else is no fragment: a link cut
/// short, one issued before records were signed, or one with text after it.
#[test]
fn a_fragment_reads_back_and_nothing_else_reads() {
    let keys = LinkKeys::generate();
    let fragment = keys.fragment();
    let text = fragment.to_hex();
    assert_eq!(text.len(), 128);
    assert!(text.starts_with(&hex::encode(keys.secret)));
    assert_eq!(LinkFragment::from_hex(&text), Some(fragment.clone()));
    for wrong in ["", &text[..64], &text[..126], &format!("{text}00")] {
        assert_eq!(LinkFragment::from_hex(wrong), None, "{wrong:?}");
    }
    for printed in [format!("{fragment:?}"), format!("{keys:?}")] {
        assert!(!printed.contains(&text[..8]), "{printed}");
    }
}
