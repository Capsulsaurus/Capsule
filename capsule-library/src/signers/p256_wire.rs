//! The P-256 forms a TPM does not speak: it returns bare big-endian integers, and
//! [`P256HybridSigningKey`](capsule_core::crypto::keys::P256HybridSigningKey) takes a DER-encoded
//! ECDSA signature and a public point of fixed length.

use capsule_core::crypto::keys::HardwareSignerError;
use p256::ecdsa::Signature;

/// A big-endian integer of at most 32 bytes, left-padded to 32. A TPM may drop leading zeros.
fn left_pad_32(bytes: &[u8]) -> Result<[u8; 32], HardwareSignerError> {
    let mut out = [0u8; 32];
    let start = out
        .len()
        .checked_sub(bytes.len())
        .ok_or_else(|| HardwareSignerError::Backend("P-256 integer longer than 32 bytes".into()))?;
    out[start..].copy_from_slice(bytes);
    Ok(out)
}

/// The two integers beside each other, each at its full length.
fn pair(first: &[u8], second: &[u8]) -> Result<[u8; 64], HardwareSignerError> {
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&left_pad_32(first)?);
    out[32..].copy_from_slice(&left_pad_32(second)?);
    Ok(out)
}

/// The bare `x‖y` public point.
pub(super) fn point(x: &[u8], y: &[u8]) -> Result<[u8; 64], HardwareSignerError> {
    pair(x, y)
}

/// The DER encoding of the ECDSA signature `(r, s)`.
pub(super) fn ecdsa_der(r: &[u8], s: &[u8]) -> Result<Vec<u8>, HardwareSignerError> {
    let signature = Signature::from_slice(&pair(r, s)?)
        .map_err(|_| HardwareSignerError::Backend("invalid ECDSA signature".into()))?;
    Ok(signature.to_der().as_bytes().to_vec())
}

#[cfg(test)]
mod tests;
