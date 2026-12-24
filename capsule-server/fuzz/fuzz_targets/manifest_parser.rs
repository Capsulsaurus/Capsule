//! The server's one manifest parser over arbitrary bytes, as an asset's manifest and as a
//! derivative's: decoding never panics, and a manifest
//! that decodes re-encodes to bytes that decode to the same signed core.
#![no_main]

use capsule_server::ledger::manifest;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(parsed) = manifest::parse(data) {
        let _ = manifest::check_structure(&parsed);
        let bytes = capsule_core::cbor::to_canonical_vec(&parsed).expect("a manifest encodes");
        let back = manifest::parse(&bytes).expect("a re-encoded manifest decodes");
        assert_eq!(back.core.signing_bytes(), parsed.core.signing_bytes());
    }
    let _ = manifest::parse_valid_derivative(data);
    if let Ok(parsed) = manifest::parse_derivative(data) {
        let bytes = capsule_core::cbor::to_canonical_vec(&parsed).expect("a manifest encodes");
        let back = manifest::parse_derivative(&bytes).expect("a re-encoded manifest decodes");
        assert_eq!(back.core.signing_bytes(), parsed.core.signing_bytes());
    }
});
