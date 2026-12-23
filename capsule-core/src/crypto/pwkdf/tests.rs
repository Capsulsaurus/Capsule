use super::*;

const PURPOSE: WrapPurpose = WrapPurpose::RecoveryEscrow;

// A token cost, which only a test build accepts; the production tier table is asserted in
// `primitives` without paying the 128–512 MiB hashing cost.
fn fast() -> Argon2Params {
    Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    }
}

#[test]
fn wrap_unwrap_round_trip() {
    let secret = [0x42u8; 32];
    let blob = wrap_with(PURPOSE, &secret, b"correct horse battery staple", fast()).unwrap();
    let out = unwrap(PURPOSE, &blob, b"correct horse battery staple").unwrap();
    assert_eq!(out.as_slice(), secret);
}

#[test]
fn wrong_passphrase_is_rejected() {
    let blob = wrap_with(PURPOSE, &[1u8; 32], b"right", fast()).unwrap();
    assert_eq!(
        unwrap(PURPOSE, &blob, b"wrong"),
        Err(CryptoError::Auth(
            "unwrap: wrong passphrase or corrupt blob"
        ))
    );
}

#[test]
fn tampered_ciphertext_is_rejected() {
    let mut blob = wrap_with(PURPOSE, &[9u8; 16], b"pw", fast()).unwrap();
    blob.ciphertext[0] ^= 0x01;
    assert!(unwrap(PURPOSE, &blob, b"pw").is_err());
}

#[test]
fn parameters_recorded_in_band_enable_cross_tier_unwrap() {
    // Wrap with one parameter set; unwrap reads the params from the blob, not from a
    // caller-supplied tier — so a blob made on a "desktop" opens on a "phone".
    let desktopish = Argon2Params {
        mem_kib: 96,
        t_cost: 2,
        p_cost: 1,
    };
    let blob = wrap_with(PURPOSE, b"master-key-bytes", b"passphrase", desktopish).unwrap();
    assert_eq!(blob.mem_kib, 96);
    assert_eq!(blob.t_cost, 2);
    assert_eq!(
        unwrap(PURPOSE, &blob, b"passphrase").unwrap().as_slice(),
        b"master-key-bytes"
    );
}

#[test]
fn distinct_salts_make_blobs_unique() {
    let a = wrap_with(PURPOSE, &[0u8; 32], b"pw", fast()).unwrap();
    let b = wrap_with(PURPOSE, &[0u8; 32], b"pw", fast()).unwrap();
    assert_ne!(a.salt, b.salt);
    assert_ne!(a.ciphertext, b.ciphertext);
}

/// Every parameter one step past either end, with the others at the floor.
fn out_of_bounds() -> Vec<Argon2Params> {
    let floor = Argon2Params::FLOOR;
    let ceiling = Argon2Params::CEILING;
    vec![
        Argon2Params {
            mem_kib: floor.mem_kib - 1,
            ..floor
        },
        Argon2Params {
            t_cost: floor.t_cost - 1,
            ..floor
        },
        Argon2Params { p_cost: 0, ..floor },
        Argon2Params {
            mem_kib: ceiling.mem_kib + 1,
            ..floor
        },
        Argon2Params {
            mem_kib: u32::MAX,
            ..floor
        },
        Argon2Params {
            t_cost: ceiling.t_cost + 1,
            ..floor
        },
        Argon2Params {
            p_cost: ceiling.p_cost + 1,
            ..floor
        },
    ]
}

fn refused(p: Argon2Params) -> CryptoError {
    CryptoError::PasswordCost {
        mem_kib: p.mem_kib,
        t_cost: p.t_cost,
        p_cost: p.p_cost,
    }
}

/// A cost out of bounds is refused by the writer and by the reader, as itself and never as a wrong
/// passphrase. The dearest of these would take terabytes, so passing also shows that nothing ran.
#[test]
fn a_cost_out_of_bounds_is_refused_before_it_is_paid() {
    let honest = wrap_with(PURPOSE, &[1u8; 32], b"pw", fast()).unwrap();
    for params in out_of_bounds() {
        assert!(!params.within_bounds(), "{params:?}");
        assert_eq!(
            wrap_with(PURPOSE, &[1u8; 32], b"pw", params),
            Err(refused(params))
        );
        assert_eq!(
            derive_wrap_key(b"pw", &[0; 32], params),
            Err(refused(params))
        );
        let hostile = WrappedSecret {
            mem_kib: params.mem_kib,
            t_cost: params.t_cost,
            p_cost: params.p_cost,
            ..honest.clone()
        };
        assert_eq!(unwrap(PURPOSE, &hostile, b"pw"), Err(refused(params)));
    }
}

/// The bounds admit both ends and every tier a writer uses, and refuse the token cost the test
/// exception exists for, so a build without the exception refuses it too.
#[test]
fn the_bounds_admit_every_tier_and_no_test_cost() {
    for params in [
        Argon2Params::FLOOR,
        Argon2Params::CEILING,
        DeviceTier::LowRam.params(),
        DeviceTier::Normal.params(),
        DeviceTier::Desktop.params(),
    ] {
        assert!(params.within_bounds(), "{params:?}");
        assert_eq!(check_cost(params), Ok(()));
    }
    assert!(!fast().within_bounds());
    const { assert!(TEST_COST_KIB < Argon2Params::FLOOR.mem_kib) };
}

#[test]
fn a_wrap_opens_only_for_its_own_purpose() {
    let purposes = [
        WrapPurpose::RecoveryEscrow,
        WrapPurpose::LibraryPassphrase,
        WrapPurpose::ShareScope,
    ];
    for made in purposes {
        let blob = wrap_with(made, &[7u8; 32], b"one passphrase", fast()).unwrap();
        for opened in purposes {
            assert_eq!(
                unwrap(opened, &blob, b"one passphrase").is_ok(),
                made == opened,
                "{made:?} opened as {opened:?}"
            );
        }
    }
}

/// The associated data is a format: another implementation has to build the same bytes.
#[test]
fn the_associated_data_is_the_label_the_parameters_and_the_salt() {
    let params = Argon2Params {
        mem_kib: 0x0001_0203,
        t_cost: 4,
        p_cost: 5,
    };
    let mut expected = b"password-wrap/share-scope/v1".to_vec();
    expected.extend([0, 1, 2, 3, 0, 0, 0, 4, 0, 0, 0, 5]);
    expected.extend([0xAB; 32]);
    assert_eq!(
        WrapPurpose::ShareScope.associated_data(params, &[0xAB; 32]),
        expected
    );
}
