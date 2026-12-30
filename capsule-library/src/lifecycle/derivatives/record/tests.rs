use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::{AmkVersion, HybridSigningKey};
use capsule_core::crypto::provenance::{
    DERIVATIVE_MANIFEST_VERSION, DerivativeCore, GeneratorFamily,
};

use super::*;

/// A signed manifest of the tier `role` in the schema `version`, told from others by `n`.
fn manifest(role: DerivativeRole, version: &str, n: u8) -> DerivativeManifest {
    let core = DerivativeCore {
        version: version.to_owned(),
        crypto_suite_id: 1,
        protocol_version: None,
        amk_version: Some(AmkVersion(1)),
        source_asset_id: Uuid::from_u128(1),
        role,
        format: "image/avif".to_owned(),
        ciphertext_hash: Hash32([n; 32]),
        nonce_prefix: [n; 7],
        plaintext_size: 1,
        key_commitment: Hash32([n; 32]),
        chunk_root: Hash32([n; 32]),
        generated_by_device: Uuid::from_u128(2),
        generated_by_client: "test".to_owned(),
        model_id: None,
        model_version: None,
        generator: Some(Generator {
            family: GeneratorFamily::Still,
            version: 1,
            params: 1,
        }),
        generated_at: "2026-09-02T00:00:00Z".to_owned(),
        prior_provenance_hash: None,
        unknown: std::collections::BTreeMap::default(),
    };
    let key = |seed: u8| HybridSigningKey::from_seed_bytes(&[seed; 32], &[seed + 1; 32]);
    core.sign(&key(1), &key(3)).unwrap()
}

fn known(role: DerivativeRole, n: u8) -> DerivativeManifest {
    manifest(role, DERIVATIVE_MANIFEST_VERSION, n)
}

fn bytes_of(manifests: &[DerivativeManifest]) -> Vec<u8> {
    cbor::to_canonical_vec(&manifests.to_vec()).unwrap()
}

fn replaced(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
    [&bytes[..at], to, &bytes[at + from.len()..]].concat()
}

/// The three ways a later version can sign what this one does not know stay byte for byte, in their
/// place, through a change of the rest. Only a tier that it went on with is left to it.
#[test]
fn an_entry_of_a_newer_version_stays_byte_for_byte() {
    use DerivativeRole::{Preview, Thumbnail};
    let later_schema = DERIVATIVE_MANIFEST_VERSION.replace("v1", "v2");
    let of_tier = {
        let one = bytes_of(&[known(Preview, 2)]);
        // Longer by two, so not the text that was signed: this build cannot tell and need not.
        replaced(&one, b"\x67preview", b"\x69poster-4k")[1..].to_vec()
    };
    let of_schema = bytes_of(&[manifest(Thumbnail, &later_schema, 3)])[1..].to_vec();
    let first = bytes_of(&[known(Preview, 1)])[1..].to_vec();
    let stored = [&[0x83][..], &of_tier, &first, &of_schema].concat();

    let (mut record, damage) = DerivativeRecord::decode(&stored);
    assert_eq!(damage, None);
    assert_eq!(record.manifests(), [known(Preview, 1)]);
    assert!(record.is_newer(Thumbnail) && !record.is_newer(Preview));
    assert_eq!(record.encode().unwrap(), stored, "nothing was changed");

    record.push(known(Preview, 4)).unwrap();
    let added = bytes_of(&[known(Preview, 4)])[1..].to_vec();
    let expected = [&[0x84][..], &of_tier, &first, &of_schema, &added].concat();
    assert_eq!(record.encode().unwrap(), expected);
    record.remove(|_| true);
    let expected = [&[0x82][..], &of_tier, &of_schema].concat();
    assert_eq!(record.encode().unwrap(), expected);
}

/// What no version wrote is damage. Then nothing of this version's counts, because what is left does
/// not say all that was sent, and a whole entry of a newer version stays.
#[test]
fn damage_is_told_from_a_newer_version() {
    use DerivativeRole::{Preview, Thumbnail};
    let whole = bytes_of(&[known(Thumbnail, 1), known(Preview, 2)]);
    let damaged = [
        ("empty", Vec::new()),
        ("text", b"?".to_vec()),
        ("zeros", vec![0; whole.len()]),
        ("half", whole[..whole.len() / 2].to_vec()),
        ("without its end", whole[..whole.len() - 1].to_vec()),
        ("more than it says", [&whole[..], b"?"].concat()),
        ("a name", replaced(&whole, b"nonce_prefix", b"nonce_prefiy")),
        (
            "a role that is no text",
            replaced(&whole, b"\x69thumbnail", b"\x49thumbnail"),
        ),
        ("the end in zeros", {
            let mut bytes = whole.clone();
            let from = bytes.len() - 64;
            bytes[from..].fill(0);
            bytes
        }),
    ];
    for (what, bytes) in damaged {
        let (record, damage) = DerivativeRecord::decode(&bytes);
        assert!(damage.is_some(), "{what}");
        assert_eq!(record, DerivativeRecord::default(), "{what}");
    }

    let later = replaced(&whole, b"thumbnail", b"animation");
    let (record, damage) =
        DerivativeRecord::decode(&replaced(&later, b"\x67preview", b"\x47preview"));
    assert!(damage.is_some());
    assert_eq!((record.manifests(), record.0.len()), (Vec::new(), 1));
}

/// A codec, an encoder version and a row of settings of a later version are read like any other, and a
/// new kind of code that makes derivatives leaves its tier to that version.
#[test]
fn a_later_encoder_is_read_and_a_later_kind_of_one_is_kept() {
    let mut later = known(DerivativeRole::Preview, 1);
    later.core.format = "image/heic-next".to_owned();
    later.core.generator = Some(Generator {
        family: GeneratorFamily::Still,
        version: u16::MAX,
        params: u16::MAX,
    });
    let bytes = bytes_of(&[later.clone()]);
    let (record, damage) = DerivativeRecord::decode(&bytes);
    assert_eq!((record.manifests(), damage), (vec![later], None));

    let bytes = replaced(&bytes, b"\x65still", b"\x65mixed");
    let (record, damage) = DerivativeRecord::decode(&bytes);
    assert_eq!((record.manifests(), damage), (Vec::new(), None));
    assert!(record.is_newer(DerivativeRole::Preview));
    assert_eq!(record.encode().unwrap(), bytes);
}

/// The bytes are those of the plain array, whatever its length.
#[test]
fn a_record_is_a_canonical_array() {
    for count in [0, 1, 23, 24, 255, 256] {
        let manifests = vec![known(DerivativeRole::Preview, 1); count];
        let bytes = bytes_of(&manifests);
        assert_eq!(DerivativeRecord::of(&manifests).encode().unwrap(), bytes);
        let (record, damage) = DerivativeRecord::decode(&bytes);
        assert_eq!((record.manifests(), damage), (manifests, None), "{count}");
    }
}
