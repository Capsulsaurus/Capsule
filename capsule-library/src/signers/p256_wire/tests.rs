use super::*;

/// The scalars come back as the TPM had them, whatever zeros it dropped, in the DER form the P-256
/// signer reads.
#[test]
fn a_signature_is_der_whatever_the_length_of_its_scalars() {
    let mut full = [0x11; 32];
    full[0] = 0x22;
    for (r, s) in [(&full[..], &full[..]), (&full[..], &[0x07][..])] {
        let der = ecdsa_der(r, s).unwrap();
        let signature = Signature::from_der(&der).unwrap();
        let raw = signature.to_bytes();
        assert_eq!(raw[..32], left_pad_32(r).unwrap());
        assert_eq!(raw[32..], left_pad_32(s).unwrap());
    }
}

#[test]
fn a_malformed_integer_is_refused() {
    assert!(ecdsa_der(&[0; 32], &[1; 32]).is_err(), "r is zero");
    assert!(ecdsa_der(&[1; 33], &[1; 32]).is_err());
    assert!(point(&[1; 32], &[1; 33]).is_err());
}

#[test]
fn a_point_keeps_a_coordinate_with_a_leading_zero_in_place() {
    let point = point(&[1; 31], &[2; 32]).unwrap();
    assert_eq!(point[0], 0);
    assert_eq!(point[1..32], [1; 31]);
    assert_eq!(point[32..], [2; 32]);
}
