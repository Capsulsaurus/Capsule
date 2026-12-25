//! The safety number of two accounts: what two people read to each other to know that each holds the
//! other's real identity key (SSoT: [Cryptography — Devices § Safety Numbers]).
//!
//! Unlike the [safety code](super::safety_code()) of a device enrollment, there is no ceremony with
//! fresh randomness behind it: the keys are static, so whoever makes keys can search for ones that
//! give a wanted number. The number is therefore long. Sixty digits are 199 bits, and a server that
//! puts itself between two people needs keys that give both the same number, a search of about 2^99.
//!
//! [Cryptography — Devices § Safety Numbers]: https://docs/design/cryptography/devices/#safety-numbers

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::hybrid_sig::HybridVerifyingKey;
use crate::crypto::kdf;
use crate::crypto::label::Label;

/// How many decimal digits a safety number has.
pub const SAFETY_NUMBER_DIGITS: usize = 60;

/// The digits per displayed group.
pub const SAFETY_NUMBER_GROUP: usize = 5;

/// The safety number of accounts `a` and `b`, each its id and its identity key. The order does not
/// matter, so both people see the same one: twelve groups of five digits, with single spaces.
#[must_use]
pub fn safety_number(a: (Uuid, &HybridVerifyingKey), b: (Uuid, &HybridVerifyingKey)) -> String {
    let (first, second) = if a.0 <= b.0 { (a, b) } else { (b, a) };
    let mut hasher = Sha256::new();
    for (user_id, key) in [first, second] {
        // A key has one of two lengths, so it is written before the key.
        let key = key.to_bytes();
        let len = u64::try_from(key.len()).expect("a key length fits in u64");
        hasher.update(user_id.as_bytes());
        hasher.update(len.to_be_bytes());
        hasher.update(&key);
    }
    let groups = SAFETY_NUMBER_DIGITS / SAFETY_NUMBER_GROUP;
    let bytes = kdf::hkdf_sha512(
        &hasher.finalize(),
        b"",
        Label::ContactNumber,
        groups * SAFETY_NUMBER_GROUP,
    );
    // Five bytes to five digits: the bias is below 10^5 / 2^40.
    bytes
        .chunks(SAFETY_NUMBER_GROUP)
        .map(|chunk| {
            let value = chunk
                .iter()
                .fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
            format!("{:05}", value % 100_000)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
