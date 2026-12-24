use super::*;

const ID: Uuid = Uuid::from_u128(0x1D);

fn sealed(master: &MasterKey) -> SealedSecret {
    SealedSecret::seal(master, SealedSecretKind::DropKey, ID, &[7; 32])
}

#[test]
fn a_sealed_secret_survives_its_bytes_and_opens_for_its_object_only() {
    let master = MasterKey::from_bytes([1; 32]);
    let bytes = sealed(&master).to_bytes();
    assert!(bytes.len() <= MAX_SEALED_SECRET_LEN);
    let back = SealedSecret::from_bytes(&bytes).unwrap();
    assert_eq!(
        *back.open(&master, SealedSecretKind::DropKey, ID).unwrap(),
        [7; 32]
    );

    assert!(matches!(
        back.open(&master, SealedSecretKind::DropKey, Uuid::from_u128(2)),
        Err(CryptoError::Malformed(_))
    ));
    assert!(matches!(
        back.open(
            &MasterKey::from_bytes([2; 32]),
            SealedSecretKind::DropKey,
            ID
        ),
        Err(CryptoError::Auth(_))
    ));
}

/// The readable fields are not what binds: a server that relabels one link's secret as another's
/// makes a record that says the right thing and does not open.
#[test]
fn a_relabelled_secret_does_not_open() {
    let master = MasterKey::from_bytes([1; 32]);
    let other = Uuid::from_u128(2);
    let relabelled = SealedSecret {
        id: other,
        ..sealed(&master)
    };
    assert!(matches!(
        relabelled.open(&master, SealedSecretKind::DropKey, other),
        Err(CryptoError::Auth(_))
    ));
}

#[test]
fn another_version_or_shape_is_refused() {
    let master = MasterKey::from_bytes([1; 32]);
    let newer = SealedSecret {
        version: "sealed-secret/v2".to_owned(),
        ..sealed(&master)
    };
    assert!(matches!(
        newer.open(&master, SealedSecretKind::DropKey, ID),
        Err(CryptoError::Malformed(_))
    ));
    assert!(SealedSecret::from_bytes(b"not a record").is_err());
    assert!(SealedSecret::from_bytes(&[0; MAX_SEALED_SECRET_LEN + 1]).is_err());
}

/// The secret itself appears nowhere in what the server is given.
#[test]
fn the_bytes_do_not_hold_the_secret() {
    let bytes = sealed(&MasterKey::from_bytes([1; 32])).to_bytes();
    assert!(!bytes.windows(8).any(|window| window == [7; 8]));
}
